pub mod aliases;
pub mod cache;
pub mod custom;
mod fetch;
pub mod litellm;
pub mod lookup;
pub mod models_dev;
pub mod openrouter;
pub(crate) mod provenance;
mod refresh;
mod self_hosted;

use custom::CustomPricing;
use lookup::{compute_cost, LookupResult, PricingLookup, ResolutionEvidence, ResolutionKind};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OnceCell};

use crate::TokenBreakdown;

pub use crate::EstimateSource;
pub use litellm::ModelPricing;
pub use refresh::PricingRefreshReport;

static PRICING_SERVICE: SharedPricing = SharedPricing::const_new(None);
static OFFLINE_PRICING_SERVICE: OnceCell<Arc<PricingService>> = OnceCell::const_new();

/// The pricing every report in this process uses, and when it was loaded.
type SharedPricing = Mutex<Option<(Instant, Arc<PricingService>)>>;

/// How long a running process keeps its pricing. The disk cache lasts as long, so a
/// short command never loads twice, and a server sees new models and prices.
const RELOAD_INTERVAL: Duration = Duration::from_secs(cache::CACHE_TTL_SECS);

/// Return the shared pricing, loading it first when it is missing or older than
/// `max_age`. A failed reload keeps the pricing that is already there.
async fn load_shared<F>(
    shared: &SharedPricing,
    max_age: Duration,
    load: impl FnOnce() -> F,
) -> Result<Arc<PricingService>, String>
where
    F: Future<Output = Result<PricingService, String>>,
{
    let mut shared = shared.lock().await;
    if let Some((loaded, service)) = shared.as_ref() {
        if loaded.elapsed() < max_age {
            return Ok(Arc::clone(service));
        }
    }
    let service = match (load().await, shared.take()) {
        (Ok(service), _) => Arc::new(service),
        (Err(_), Some((_, service))) => service,
        (Err(error), None) => return Err(error),
    };
    *shared = Some((Instant::now(), Arc::clone(&service)));
    Ok(service)
}

// @keep: documents non-obvious filtering behavior — without this, the next person
// will wonder why github_copilot entries disappear from the pricing data.
/// Provider prefixes in LiteLLM data that use subscription-based pricing ($0.00)
/// and should be excluded from pay-per-token cost estimation.
const EXCLUDED_LITELLM_PREFIXES: &[&str] = &["github_copilot/"];

// @keep: explains why we do not just print the error.
/// Flatten an error and its `source()` chain into one line.
///
/// `reqwest::Error`'s `Display` is deliberately terse: a body-decode failure
/// renders as the bare string "error decoding response body", and the
/// `serde_json` cause that names the offending field and byte offset hangs off
/// `source()`, which `{}` never walks. Issue #1002 was reported with exactly
/// that message, which is why it was impossible to tell a transport failure
/// from an upstream schema change and the reporter guessed at TLS. Printing the
/// chain makes the next such report actionable.
///
/// The same terseness hides transport failures. `send()` renders every one of
/// them as "error sending request for url (...)", so a certificate rejected by
/// an intercepting proxy, a refused connection and a DNS failure are one
/// string. #1238 was reported against a Windows firewall with exactly that
/// line, and neither the reporter nor I could tell which of the three it was.
///
/// Callers must not pass errors from clients whose request URLs embed tokens or
/// credentials in query parameters: `reqwest` includes the request URL verbatim
/// in its `Display`, and this function prints that string unredacted, so any
/// secret in the URL would leak into logs and error output. Current callers use
/// header-based auth with parameter-free URLs, which is safe.
pub fn describe_error(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(inner) = source {
        parts.push(inner.to_string());
        source = inner.source();
    }
    parts.join(": ")
}

pub struct PricingService {
    custom: Arc<CustomPricing>,
    lookup: Arc<PricingLookup>,
    cost_estimates: Option<provenance::CostEstimateCapture>,
    #[cfg(test)]
    detailed_calculations: std::sync::atomic::AtomicUsize,
}

impl PricingService {
    pub fn new(
        litellm_data: HashMap<String, ModelPricing>,
        openrouter_data: HashMap<String, ModelPricing>,
    ) -> Self {
        Self::new_with_custom(CustomPricing::default(), litellm_data, openrouter_data)
    }

    pub fn new_with_custom(
        custom: CustomPricing,
        litellm_data: HashMap<String, ModelPricing>,
        openrouter_data: HashMap<String, ModelPricing>,
    ) -> Self {
        Self::new_with_custom_and_models_dev(custom, litellm_data, openrouter_data, HashMap::new())
    }

    pub fn new_with_custom_and_models_dev(
        custom: CustomPricing,
        litellm_data: HashMap<String, ModelPricing>,
        openrouter_data: HashMap<String, ModelPricing>,
        models_dev_data: HashMap<String, ModelPricing>,
    ) -> Self {
        Self {
            custom: Arc::new(custom),
            lookup: Arc::new(PricingLookup::new_with_archive(
                litellm_data,
                openrouter_data,
                Self::build_cursor_overrides(),
                Self::build_sakana_overrides(),
                models_dev_data,
                Self::build_archive_overrides(),
            )),
            cost_estimates: None,
            #[cfg(test)]
            detailed_calculations: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn detailed_calculation_count(&self) -> usize {
        self.detailed_calculations
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A graph scan shares immutable rates, but owns its captured origins so
    /// concurrent reports cannot consume each other's message metadata.
    pub(crate) fn with_cost_provenance_capture(&self) -> Self {
        Self {
            custom: Arc::clone(&self.custom),
            lookup: Arc::clone(&self.lookup),
            cost_estimates: Some(provenance::CostEstimateCapture::default()),
            #[cfg(test)]
            detailed_calculations: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(crate) fn record_cost_estimate_source(
        &self,
        message: &crate::sessions::UnifiedMessage,
        source: EstimateSource,
    ) {
        if let Some(capture) = &self.cost_estimates {
            capture.record(message, source);
        }
    }

    pub(crate) fn take_cost_estimate_source(
        &self,
        message: &crate::sessions::UnifiedMessage,
    ) -> Option<EstimateSource> {
        self.cost_estimates
            .as_ref()
            .and_then(|capture| capture.take(message))
    }

    pub(crate) fn clear_cost_estimate_sources(&self) {
        if let Some(capture) = &self.cost_estimates {
            capture.clear();
        }
    }

    // @keep: the retain logic is non-trivial (lowercase + prefix match); this doc
    // explains *why* these entries are dropped, not just *what* the code does.
    /// Filter out LiteLLM entries from subscription-based providers (e.g. github_copilot/)
    /// whose $0.00 pricing is meaningless for per-token cost estimation.
    fn filter_litellm_data(
        mut data: HashMap<String, ModelPricing>,
    ) -> HashMap<String, ModelPricing> {
        data.retain(|key, _| {
            let lower = key.to_lowercase();
            let included_provider = !EXCLUDED_LITELLM_PREFIXES
                .iter()
                .any(|prefix| lower.starts_with(prefix));
            included_provider
        });
        data.retain(|_, pricing| pricing.has_any_usable_base_rate());
        data
    }

    // @keep: Cursor-sourced pricing for models not yet in LiteLLM/OpenRouter.
    // Checked after exact/prefix matches but before fuzzy matching in PricingLookup,
    // so real upstream entries (including provider-prefixed like openai/gpt-5.3-codex)
    // always win. Source citations are required for audit trail.
    fn build_cursor_overrides() -> HashMap<String, ModelPricing> {
        // @keep: the difference between `None` and `Some(0.0)` here is load-bearing.
        // The 5th field is cache CREATION. `None` means "rate unknown", and
        // `covers_usage` then reports the row as not covering any usage that
        // populates cache_write — which excludes it from submission entirely.
        // `Some(0.0)` means "documented free". `compute_cost` already reads an
        // absent rate as 0.0, so the two produce an identical cost; only the
        // coverage verdict differs. Set it ONLY where Cursor documents cache
        // creation as free — guessing a rate would invent spend.
        /// `(model id, input, output, cache read, cache creation)`, per token.
        ///
        /// Both cache rates distinguish "unknown" from "free": `None` means the
        /// rate is undocumented, `Some(0.0)` means Cursor publishes it as free.
        type CursorRateRow = (&'static str, f64, f64, Option<f64>, Option<f64>);

        let entries: &[CursorRateRow] = &[
            // GPT-5.3 family: $1.75/$14.00 per 1M tokens, $0.175 cache read
            // Source: Cursor docs (cursor.com/en-US/docs/models), llm-stats.com
            ("gpt-5.3", 0.00000175, 0.000014, Some(1.75e-7), None),
            ("gpt-5.3-codex", 0.00000175, 0.000014, Some(1.75e-7), None),
            (
                "gpt-5.3-codex-spark",
                0.00000175,
                0.000014,
                Some(1.75e-7),
                None,
            ),
            // Composer 1: $1.25/$10.00 per 1M tokens, $0.125 cache read
            // Source: Cursor docs (cursor.com/docs/models#model-pricing)
            ("composer 1", 0.00000125, 0.00001, Some(1.25e-7), None),
            ("composer-1", 0.00000125, 0.00001, Some(1.25e-7), None),
            // Composer 1.5: $3.50/$17.50 per 1M tokens, $0.35 cache read
            // Source: Cursor docs (cursor.com/docs/models#model-pricing), issue #276
            ("composer 1.5", 0.0000035, 0.0000175, Some(3.5e-7), None),
            ("composer-1.5", 0.0000035, 0.0000175, Some(3.5e-7), None),
            // Composer 2: $0.50/$2.50 per 1M input/output, $0.20/M cache read; cache creation free
            // Composer 2 Fast: $1.50/$7.50 per 1M, $0.35/M cache read; cache creation free
            // Source: Cursor docs (cursor.com/docs/models#model-pricing)
            ("composer 2", 5e-7, 2.5e-6, Some(2e-7), Some(0.0)),
            ("composer-2", 5e-7, 2.5e-6, Some(2e-7), Some(0.0)),
            ("composer 2 fast", 1.5e-6, 7.5e-6, Some(3.5e-7), Some(0.0)),
            ("composer-2-fast", 1.5e-6, 7.5e-6, Some(3.5e-7), Some(0.0)),
            // Composer 2: $0.50/$2.50 per 1M input/output, $0.20/M cache read; cache creation free
            // Composer 2 Fast: $1.50/$7.50 per 1M, $0.35/M cache read; cache creation free
            // Source: Cursor docs (cursor.com/docs/models#model-pricing)
            ("composer-2.5", 5e-7, 2.5e-6, Some(2e-7), Some(0.0)),
            ("composer-2.5-fast", 1.5e-6, 7.5e-6, Some(3.5e-7), Some(0.0)),
        ];

        let mut overrides = HashMap::with_capacity(entries.len());
        for (model_id, input, output, cache_read, cache_creation) in entries {
            overrides.insert(
                model_id.to_string(),
                ModelPricing {
                    input_cost_per_token: Some(*input),
                    output_cost_per_token: Some(*output),
                    cache_read_input_token_cost: *cache_read,
                    cache_creation_input_token_cost: *cache_creation,
                    ..Default::default()
                },
            );
        }
        // Grok 4.6: $2.00/$6.00 per 1M input/output, $0.50/M cache read;
        // >200K-context tier $4.00/$12.00 per 1M, $1.00/M cache read
        // Source: Cursor model docs (cursor.com/docs/models#model-pricing);
        // rates mirror models.dev xai/grok-4.6 including the >200K context tier
        overrides.insert(
            "grok-4.6".to_string(),
            ModelPricing {
                input_cost_per_token: Some(2e-6),
                output_cost_per_token: Some(6e-6),
                cache_read_input_token_cost: Some(5e-7),
                input_cost_per_token_above_200k_tokens: Some(4e-6),
                output_cost_per_token_above_200k_tokens: Some(12e-6),
                cache_read_input_token_cost_above_200k_tokens: Some(1e-6),
                ..Default::default()
            },
        );
        overrides
    }

    // @keep: Sakana-sourced pricing for `fugu-ultra`, a model not carried by
    // LiteLLM/OpenRouter/models.dev. Reports source label "Sakana" (NOT "Cursor")
    // and is consulted at the same precedence as the Cursor overrides in
    // PricingLookup — after exact/normalized/prefix upstream matches, before the
    // fuzzy stage — so any real upstream entry always wins. The ModelPricing
    // struct is built directly (not via the 4-tuple shorthand) so the >272K
    // long-context tier fields can be populated; compute_cost DOES read those
    // *_above_272k_tokens fields when input/output/cache-read token volume
    // crosses 272K, so they are live, not inert.
    //
    // Rates source: https://console.sakana.ai/pricing and https://sakana.ai/fugu/
    // (accessed 2026-06-22).
    //   fugu-ultra base: input $5/1M, output $30/1M, cache-read $0.50/1M.
    //   fugu-ultra >272K-context tier: input $10/1M, output $45/1M, cache-read $1/1M.
    //
    // NOTE: there is deliberately NO `fugu` (non-ultra) entry. `fugu` is a
    // router/orchestrator billed at "the standard rate of the underlying
    // top-tier model involved" (https://sakana.ai/fugu/, accessed 2026-06-22):
    // the effective rate is variable per request and is NOT recoverable from the
    // session log, which only records model="fugu" with no record of which
    // underlying model actually served the request. Assigning any fixed
    // per-token rate to bare `fugu` would therefore be incorrect, so it is left
    // unpriced (callers fall through to the normal lookup chain / report no price).
    fn build_sakana_overrides() -> HashMap<String, ModelPricing> {
        let mut overrides = HashMap::with_capacity(1);
        overrides.insert(
            "fugu-ultra".to_string(),
            ModelPricing {
                // Base rates.
                input_cost_per_token: Some(5e-6),
                output_cost_per_token: Some(3e-5),
                cache_read_input_token_cost: Some(5e-7),
                cache_creation_input_token_cost: None,
                // >272K-context tier (consumed by compute_cost's tiered walk).
                input_cost_per_token_above_272k_tokens: Some(1e-5),
                output_cost_per_token_above_272k_tokens: Some(4.5e-5),
                cache_read_input_token_cost_above_272k_tokens: Some(1e-6),
                ..Default::default()
            },
        );
        overrides
    }

    // @keep: a snapshot of published first-party rates for models no live
    // dataset carries first-party. LiteLLM, OpenRouter and models.dev all
    // describe the CURRENT catalogue from resellers as well as vendors: once
    // a provider retires a model those rows are dropped, and some current
    // models were never listed first-party at all (only `deepinfra/*`,
    // `z-ai/*`, `openrouter/*` reseller keys exist). In both cases every
    // historical session that used the model at the publishing endpoint
    // silently loses its price without this memory, and a reseller row that
    // merely shares the model name wins by precedence as an unverified
    // guess. This archive is the only place that memory lives.
    //
    // Precedence is the same slot as the Cursor/Sakana overrides in
    // PricingLookup - after every upstream exact/normalized/prefix match, before
    // the fuzzy stage - so while a row is still live upstream the archive never
    // answers, and once upstream drops it the archive answers with that model's
    // own last rate instead of letting fuzzy elect a neighbouring row.
    //
    // Keys are provider-qualified on purpose. Each vendor bills these rates
    // on its own API; a request routed through another endpoint is a
    // different tariff. With a matching root, a same-vendor hint resolves
    // ProviderScoped with matching provider identity (submission-safe), and
    // any other hint stays an estimate.
    //
    // Rates verified 2026-09-02 against both live datasets: models.dev keys them
    // exactly as written here, LiteLLM keys them bare (`claude-haiku-4-5`, ...)
    // at the same numbers. Cache read is 0.1x input and cache creation 1.25x
    // input, matching Anthropic's published multipliers.
    //
    // NOTE: there is deliberately NO `openai/codex-auto-review` entry, and no
    // entry for any other routing label. OpenAI publishes no tariff for it -
    // all three datasets carry zero `auto-review` keys (checked 2026-09-02), so
    // the number an earlier draft archived was not a published rate but
    // Tokscale's own fuzzy election of a neighbouring `gpt-5.1-codex-mini` row,
    // which the lookup path deliberately reports as not submission-safe.
    // Archiving it would promote that guess to authoritative and let it
    // overwrite real cost on the server. Leaving it unpriced is the intended
    // outcome: its date joins `incomplete_cost_dates` and the previously stored
    // cost is preserved.
    fn build_archive_overrides() -> HashMap<String, ModelPricing> {
        /// `(model id, input, output, cache read, cache creation)`, per token.
        /// Cache creation is `None` where the vendor publishes no such bucket
        /// (Zhipu, Xiaomi and Tencent document cached-input reads but no
        /// cache-write tariff): usage populating that bucket then stays
        /// unpriced rather than billed at an invented rate.
        type ArchivedRateRow = (&'static str, f64, f64, f64, Option<f64>);

        // Every first-party Claude row the narrowest dataset still carries, so
        // whichever one is retired next already has its last published rate
        // here. models.dev is that dataset: as of 2026-09-02 it lists
        // haiku-4-5, sonnet-4-5, sonnet-4-6, opus-4-5, opus-4-6, opus-4-7,
        // opus-4-8, opus-5, sonnet-5 and the two fable-5 rows. The current
        // flagships (opus-5, sonnet-5, fable-5*) are left out on purpose --
        // nothing retires the model that is shipping.
        let entries: &[ArchivedRateRow] = &[
            // Claude Haiku 4.5: $1.00/$5.00 per 1M, $0.10 cache read, $1.25 cache write.
            (
                "anthropic/claude-haiku-4-5",
                1e-6,
                5e-6,
                1e-7,
                Some(1.25e-6),
            ),
            // Claude Sonnet 4.5 / 4.6: $3.00/$15.00 per 1M, $0.30 cache read,
            // $3.75 cache write. 4.5 is the oldest Sonnet any of the three
            // still carries.
            (
                "anthropic/claude-sonnet-4-5",
                3e-6,
                1.5e-5,
                3e-7,
                Some(3.75e-6),
            ),
            (
                "anthropic/claude-sonnet-4-6",
                3e-6,
                1.5e-5,
                3e-7,
                Some(3.75e-6),
            ),
            // Claude Opus 4.5 / 4.6 / 4.7 / 4.8: $5.00/$25.00 per 1M, $0.50
            // cache read, $6.25 cache write. 4.5 is the oldest Opus carried by
            // all three, so it is the next one due to fall off -- LiteLLM and
            // OpenRouter still list opus-4 and opus-4-1 (and LiteLLM
            // claude-3-opus), but models.dev has already dropped them, so
            // their rates cannot be cross-checked and they are not archived.
            (
                "anthropic/claude-opus-4-5",
                5e-6,
                2.5e-5,
                5e-7,
                Some(6.25e-6),
            ),
            (
                "anthropic/claude-opus-4-6",
                5e-6,
                2.5e-5,
                5e-7,
                Some(6.25e-6),
            ),
            (
                "anthropic/claude-opus-4-7",
                5e-6,
                2.5e-5,
                5e-7,
                Some(6.25e-6),
            ),
            (
                "anthropic/claude-opus-4-8",
                5e-6,
                2.5e-5,
                5e-7,
                Some(6.25e-6),
            ),
            // Zhipu GLM-5.2 / GLM-5.3: $1.40/$4.40 per 1M, $0.26 cached
            // input, no published cache-write tariff (cached-input storage
            // is "Limited-time Free"). No live dataset carries a first-party
            // row -- only the `z-ai/*` reseller keys -- so a `zhipu` hint
            // resolved as an unverified guess. Verified 2026-09-03 against
            // https://docs.z.ai/guides/overview/pricing ("Latest Models":
            // GLM-5.3 and GLM-5.2 at $1.4 in / $0.26 cached / $4.4 out) and
            // https://bigmodel.cn/pricing (8元 in / 28元 out / 2元
            // cache-hit per M tokens, flat 1M context, no tiers).
            ("zhipu/glm-5.2", 1.4e-6, 4.4e-6, 0.26e-6, None),
            ("zhipu/glm-5.3", 1.4e-6, 4.4e-6, 0.26e-6, None),
            ("zai/glm-5.2", 1.4e-6, 4.4e-6, 0.26e-6, None),
            ("zai/glm-5.3", 1.4e-6, 4.4e-6, 0.26e-6, None),
            // Xiaomi MiMo-V2.5: $0.14/$0.28 per 1M, $0.0028 cached input,
            // no published cache-write tariff (only cache-hit vs cache-miss
            // input). No live dataset carries a first-party row -- only the
            // `openrouter/xiaomi/*` marketplace key -- so a `xiaomi` hint
            // resolved as an unverified guess. Verified 2026-09-03 against
            // https://mimo.mi.com/docs/en-US/pricing (MiMo-V2.5: $0.0028
            // cache-hit / $0.14 cache-miss input / $0.28 output per MTok,
            // flat to 1M context since the 2026-05-27 permanent cut).
            ("xiaomi/mimo-v2.5", 0.14e-6, 0.28e-6, 0.0028e-6, None),
            ("mimo/mimo-v2.5", 0.14e-6, 0.28e-6, 0.0028e-6, None),
            // Tencent Hunyuan HY3: $0.132/$0.528 per 1M, $0.033 cache-hit;
            // HY4-Preview: $0.834/$2.501 per 1M, $0.042 cache-hit. Neither
            // publishes a separate cache-write tariff. No live dataset
            // carries a first-party row -- only `deepinfra/tencent/*` and
            // `crossmodel/tencent/*` reseller keys -- so a `tencent` hint
            // resolved as an unverified guess. Verified 2026-09-03 against
            // https://cloud.tencent.com/document/product/1823/130055
            // (Hy3: 1元 in / 4元 out / 0.25元 cache-hit; Hy4 preview: 6元
            // in / 18元 out / 0.3元 cache-hit per M tokens, flat) and the
            // Intl sheet https://intl.cloud.tencent.com/document/product/1300/78937
            // (USD numbers archived here, matching the datasets' currency).
            ("tencent/hy3", 0.132e-6, 0.528e-6, 0.033e-6, None),
            ("tencent/hy4-preview", 0.834e-6, 2.501e-6, 0.042e-6, None),
            ("hunyuan/hy3", 0.132e-6, 0.528e-6, 0.033e-6, None),
            ("hunyuan/hy4-preview", 0.834e-6, 2.501e-6, 0.042e-6, None),
        ];

        let mut overrides = HashMap::with_capacity(entries.len());
        for (model_id, input, output, cache_read, cache_creation) in entries {
            overrides.insert(
                model_id.to_string(),
                ModelPricing {
                    input_cost_per_token: Some(*input),
                    output_cost_per_token: Some(*output),
                    cache_read_input_token_cost: Some(*cache_read),
                    cache_creation_input_token_cost: *cache_creation,
                    ..Default::default()
                },
            );
        }
        overrides
    }

    async fn fetch_inner() -> Result<Self, String> {
        let (litellm_result, openrouter_data, models_dev_result) = tokio::join!(
            litellm::fetch(),
            openrouter::fetch_all_mapped(),
            models_dev::fetch()
        );

        Self::combine_fetched_sources(
            litellm_result,
            openrouter_data,
            models_dev_result,
            litellm::load_cached_any_age,
            openrouter::load_cached_any_age,
            models_dev::load_cached_any_age,
            CustomPricing::load_from_default_path(),
        )
    }

    /// Degrade one failed source to its own stale cache, else to nothing.
    fn degrade_source(
        label: &str,
        result: Result<HashMap<String, ModelPricing>, String>,
        cached: impl FnOnce() -> Option<HashMap<String, ModelPricing>>,
    ) -> HashMap<String, ModelPricing> {
        match result {
            Ok(data) => data,
            Err(error) => {
                let cached = cached();
                crate::tui_signal::emit_or_defer_stderr(format!(
                    "[tokscale] Warning: {} pricing fetch failed ({}); {}",
                    label,
                    error,
                    if cached.is_some() {
                        "falling back to the cached copy"
                    } else {
                        "continuing with the remaining pricing sources"
                    }
                ));
                cached.unwrap_or_default()
            }
        }
    }

    // @keep: the asymmetry this removes was load-bearing and non-obvious.
    /// Assemble a service from whatever the three upstream sources returned.
    ///
    /// No single source may be fatal. LiteLLM is the largest dataset, but it is
    /// not the only one, and propagating its fetch error made every command
    /// that prices tokens — `submit` included — dead in the water whenever
    /// raw.githubusercontent.com was unreachable or served something we could
    /// not decode (#1002). Every dynamic source now preserves fetch failure as
    /// an error here, degrades to its own stale cache, and finally to nothing;
    /// the surviving sources still price what they cover. Submission safety is
    /// checked against the actual filtered messages later, rather than treating
    /// an empty dynamic dataset as a construction failure: custom and bundled
    /// pricing remain useful during an outage.
    fn combine_fetched_sources(
        litellm_result: Result<HashMap<String, ModelPricing>, String>,
        openrouter_result: Result<HashMap<String, ModelPricing>, String>,
        models_dev_result: Result<HashMap<String, ModelPricing>, String>,
        litellm_cached: impl FnOnce() -> Option<HashMap<String, ModelPricing>>,
        openrouter_cached: impl FnOnce() -> Option<HashMap<String, ModelPricing>>,
        models_dev_cached: impl FnOnce() -> Option<HashMap<String, ModelPricing>>,
        custom: CustomPricing,
    ) -> Result<Self, String> {
        let litellm_data = Self::filter_litellm_data(Self::degrade_source(
            "LiteLLM",
            litellm_result,
            litellm_cached,
        ));
        let models_dev_data =
            Self::degrade_source("models.dev", models_dev_result, models_dev_cached);
        let openrouter_data =
            Self::degrade_source("OpenRouter", openrouter_result, openrouter_cached);

        Ok(Self::new_with_custom_and_models_dev(
            custom,
            litellm_data,
            openrouter_data,
            models_dev_data,
        ))
    }

    fn from_cached_datasets(
        litellm_data: Option<HashMap<String, ModelPricing>>,
        openrouter_data: Option<HashMap<String, ModelPricing>>,
        models_dev_data: Option<HashMap<String, ModelPricing>>,
    ) -> Option<Self> {
        let custom = CustomPricing::load_from_default_path();
        if litellm_data.is_none()
            && openrouter_data.is_none()
            && models_dev_data.is_none()
            && custom.is_empty()
        {
            return None;
        }

        Some(Self::new_with_custom_and_models_dev(
            custom,
            Self::filter_litellm_data(litellm_data.unwrap_or_default()),
            openrouter_data.unwrap_or_default(),
            models_dev_data.unwrap_or_default(),
        ))
    }

    /// True when this service holds pricing from at least one source that can
    /// fail to load — the three fetchable upstreams, or the user's
    /// `custom-pricing.json`.
    ///
    /// Mirrors the signal `from_cached_datasets` uses to decide a cached
    /// service is worth building at all. Callers that must distinguish "this
    /// model has no published price" from "no pricing dataset loaded" need
    /// this, because an empty service answers `false` to every coverage
    /// question and is otherwise indistinguishable from healthy pricing that
    /// happens not to cover the model in hand.
    pub fn has_pricing_data(&self) -> bool {
        !self.custom.is_empty() || self.lookup.has_upstream_dataset()
    }

    pub fn load_cached_any_age() -> Option<Self> {
        Self::from_cached_datasets(
            litellm::load_cached_any_age(),
            openrouter::load_cached_any_age(),
            models_dev::load_cached_any_age(),
        )
    }

    pub async fn get_or_init() -> Result<Arc<PricingService>, String> {
        if crate::network::is_offline() {
            return Ok(Arc::clone(
                OFFLINE_PRICING_SERVICE
                    .get_or_init(|| async {
                        Arc::new(Self::load_cached_any_age().unwrap_or_else(|| {
                            Self::new_with_custom(
                                CustomPricing::load_from_default_path(),
                                HashMap::new(),
                                HashMap::new(),
                            )
                        }))
                    })
                    .await,
            ));
        }
        load_shared(&PRICING_SERVICE, RELOAD_INTERVAL, Self::fetch_inner).await
    }

    /// Fetch and persist each catalog independently, bypassing its freshness TTL.
    /// Failed sources keep their previous disk cache unchanged.
    pub async fn refresh() -> Result<PricingRefreshReport, String> {
        refresh::refresh().await
    }

    pub fn lookup_with_source(
        &self,
        model_id: &str,
        force_source: Option<&str>,
    ) -> Option<LookupResult> {
        self.lookup_with_source_and_provider(model_id, force_source, None)
    }

    /// Explicit provider convenience API. Message callers must use PricingContext
    /// to keep billing identity distinct from the upstream attribution hint.
    pub fn lookup_with_source_and_provider(
        &self,
        model_id: &str,
        force_source: Option<&str>,
        provider_id: Option<&str>,
    ) -> Option<LookupResult> {
        self.lookup_context(
            &PricingContext::explicit(model_id, provider_id),
            force_source,
        )
    }

    pub fn lookup_context(
        &self,
        context: &PricingContext<'_>,
        force_source: Option<&str>,
    ) -> Option<LookupResult> {
        match force_source {
            Some(source) if source.eq_ignore_ascii_case("custom") => {
                return self.lookup_custom(context)
            }
            None => {
                if let Some(result) = self.lookup_custom(context) {
                    return Some(result);
                }
            }
            Some(_) => {}
        }
        self.lookup
            .lookup_with_source_and_provider(context.model, force_source, context.upstream_hint)
            .map(|mut selected| {
                selected.evidence.normalized |= context.raw_model != context.model;
                selected
            })
    }

    pub fn calculate_cost(
        &self,
        model_id: &str,
        input: i64,
        output: i64,
        cache_read: i64,
        cache_write: i64,
        reasoning: i64,
    ) -> f64 {
        self.calculate_cost_with_provider(
            model_id,
            None,
            &TokenBreakdown {
                input,
                output,
                cache_read,
                cache_write,
                cache_write_1h: 0,
                reasoning,
            },
        )
    }

    pub fn calculate_cost_detailed(
        &self,
        model_id: &str,
        input: i64,
        output: i64,
        cache_read: i64,
        cache_write: i64,
        reasoning: i64,
    ) -> (f64, Option<crate::EstimateSource>) {
        let usage = TokenBreakdown {
            input,
            output,
            cache_read,
            cache_write,
            cache_write_1h: 0,
            reasoning,
        };
        self.calculate_cost_detailed_with_provider(model_id, None, &usage)
    }

    /// Price `usage` and report which pricing source produced the figure.
    ///
    /// The cost is identical to what `calculate_cost_with_provider` has always
    /// returned: a custom match wins outright, even when it prices the usage at
    /// zero. The source is `None` when no rate covers the usage, so a zero that
    /// means "unpriced" is never reported as an estimate.
    pub fn calculate_cost_detailed_with_provider(
        &self,
        model_id: &str,
        provider_id: Option<&str>,
        usage: &TokenBreakdown,
    ) -> (f64, Option<crate::EstimateSource>) {
        let estimate =
            self.estimate_context(&PricingContext::explicit(model_id, provider_id), usage);
        (estimate.cost, estimate.source(usage))
    }

    /// Like [`Self::calculate_cost_detailed_with_provider`], for a usage row
    /// known to combine more than one model request: per-request full-request
    /// tiers are not applied to the aggregate.
    pub fn calculate_cost_detailed_for_multi_call_aggregate(
        &self,
        model_id: &str,
        provider_id: Option<&str>,
        usage: &TokenBreakdown,
    ) -> (f64, Option<crate::EstimateSource>) {
        let context = PricingContext {
            multi_call_aggregate: true,
            ..PricingContext::explicit(model_id, provider_id)
        };
        let estimate = self.estimate_context(&context, usage);
        (estimate.cost, estimate.source(usage))
    }

    pub fn calculate_cost_with_provider(
        &self,
        model_id: &str,
        provider_id: Option<&str>,
        usage: &TokenBreakdown,
    ) -> f64 {
        self.calculate_cost_detailed_with_provider(model_id, provider_id, usage)
            .0
    }

    pub fn covers_usage_with_provider(
        &self,
        model_id: &str,
        provider_id: Option<&str>,
        usage: &TokenBreakdown,
    ) -> bool {
        self.covers_usage_context(&PricingContext::explicit(model_id, provider_id), usage)
    }

    pub fn covers_usage_context(
        &self,
        context: &PricingContext<'_>,
        usage: &TokenBreakdown,
    ) -> bool {
        self.resolve_context(context, usage).is_some_and(|result| {
            result.evidence.is_submission_safe() && result.covers_usage(usage)
        })
    }

    /// Resolve the exact pricing evidence used to judge this usage for a
    /// leaderboard submission. Callers that explain a rejection must inspect
    /// this selected row rather than a plain lookup.
    #[cfg(test)]
    pub(crate) fn resolve_for_usage_with_provider(
        &self,
        model_id: &str,
        provider_id: Option<&str>,
        usage: &TokenBreakdown,
    ) -> Option<LookupResult> {
        self.resolve_context(&PricingContext::explicit(model_id, provider_id), usage)
    }

    pub fn resolve_context(
        &self,
        context: &PricingContext<'_>,
        usage: &TokenBreakdown,
    ) -> Option<LookupResult> {
        self.lookup_custom(context).or_else(|| {
            self.lookup
                .resolve_for_usage(context.model, context.upstream_hint, usage)
                .map(|mut selected| {
                    selected.evidence.normalized |= context.raw_model != context.model;
                    selected
                })
        })
    }

    /// Price selection, coverage and the fast-tier decision all consume this
    /// same selected row. A missing row is not a zero-price row.
    pub fn estimate_context(
        &self,
        context: &PricingContext<'_>,
        usage: &TokenBreakdown,
    ) -> PricingEstimate {
        #[cfg(test)]
        self.detailed_calculations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(selected) = self.resolve_context(context, usage) else {
            return PricingEstimate {
                cost: 0.0,
                coverage: false,
                effective_multiplier: 1.0,
                selected: None,
            };
        };
        let effective_multiplier = context.multiplier(&selected);
        let base_cost = if selected.source == "Custom" {
            compute_cost(
                &selected.pricing,
                usage.input,
                usage.output,
                usage.cache_read,
                usage.cache_write,
                usage.cache_write_1h,
                usage.reasoning,
            )
        } else if context.multi_call_aggregate {
            lookup::compute_cost_for_multi_call_aggregate(&selected, context.upstream_hint, usage)
        } else {
            lookup::compute_cost_for_lookup(&selected, context.upstream_hint, usage)
        };
        let cost = base_cost * effective_multiplier;
        let coverage = selected.evidence.is_submission_safe() && selected.covers_usage(usage);
        PricingEstimate {
            cost,
            coverage,
            effective_multiplier,
            selected: Some(selected),
        }
    }

    pub fn estimate_message(&self, message: &crate::UnifiedMessage) -> PricingEstimate {
        let mut estimate = self.estimate_context(&message.pricing_context(), &message.tokens);
        if !message.has_authoritative_cost() && message.tokens.total() > 0 && !estimate.coverage {
            warn_incomplete_pricing(&message.model_id);
        }
        if message.client == "zed"
            && message
                .provider_id
                .eq_ignore_ascii_case(crate::sessions::zed::ZED_HOSTED_PROVIDER)
        {
            estimate.effective_multiplier *= 1.1;
            estimate.cost *= 1.1;
        }
        estimate
    }

    /// Local diagnostics only. This type is never part of a submission DTO.
    pub fn explain_message(&self, message: &crate::UnifiedMessage) -> PricingExplanation {
        let estimate = self.estimate_message(message);
        let authoritative = message.has_authoritative_cost();
        let status = if authoritative {
            crate::sessions::EstimateStatus::Authoritative
        } else if estimate.coverage {
            crate::sessions::EstimateStatus::CurrentEstimate
        } else if estimate.selected.is_some() {
            crate::sessions::EstimateStatus::PartialEstimate
        } else if message.cost > 0.0
            || message.estimate_status == crate::sessions::EstimateStatus::StaleEstimate
        {
            crate::sessions::EstimateStatus::StaleEstimate
        } else {
            crate::sessions::EstimateStatus::Unpriced
        };
        let selected = if authoritative {
            None
        } else {
            estimate.selected.as_ref()
        };
        let uncovered_buckets = if authoritative || estimate.coverage {
            Vec::new()
        } else {
            estimate
                .selected
                .as_ref()
                .map(|row| row.uncovered_buckets(&message.tokens))
                .unwrap_or_default()
        };
        PricingExplanation {
            client: message.client.to_string(),
            model_id: message.model_id.to_string(),
            raw_model_id: message.pricing_context().raw_model.to_string(),
            provider_id: message.provider_id.to_string(),
            billing_identity: message.billing_identity.clone(),
            billing_provider_id: message.billing_identity.id().map(str::to_string),
            price_source: if authoritative {
                Some("ProviderReported".into())
            } else {
                selected.map(|row| row.source.clone())
            },
            scope: if authoritative {
                "reported"
            } else {
                selected.map_or("unpriced", |row| {
                    if row.source != "Custom" {
                        "upstream"
                    } else if row.matched_provider_id.is_some() {
                        "provider"
                    } else {
                        "global"
                    }
                })
            },
            matched_model_id: selected.map(|row| row.matched_key.clone()),
            matched_provider_id: selected.and_then(|row| row.matched_provider_id.clone()),
            normalized: selected.is_some_and(|row| row.evidence.normalized),
            alias_applied: selected.is_some_and(|row| row.evidence.alias_applied),
            rate_basis: if authoritative { "reported" } else { "base" },
            effective_multiplier: if authoritative {
                1.0
            } else {
                estimate.effective_multiplier
            },
            final_estimate: if authoritative {
                message.cost
            } else {
                estimate.cost
            },
            coverage: authoritative || estimate.coverage,
            uncovered_buckets,
            submission_safety_gap: selected.and_then(|row| row.evidence.submission_safety_gap()),
            estimate_status: status,
        }
    }

    fn lookup_custom(&self, context: &PricingContext<'_>) -> Option<LookupResult> {
        let mut alias_applied = false;
        let selected = self
            .custom
            .lookup_with_provider_key(context.raw_model, context.billing_provider)
            .or_else(|| {
                // Compatibility only: existing parser aliases used to reach old
                // global rules. Do not broaden new scoped rules through aliases.
                if context.raw_model != context.model {
                    let result = self.custom.lookup_with_key(context.model);
                    alias_applied = result.is_some();
                    result
                } else {
                    None
                }
            });
        selected.map(|result| LookupResult {
            pricing: result.pricing.clone(),
            source: "Custom".into(),
            matched_key: result.matched_key.to_string(),
            matched_provider_id: result.matched_provider_id.map(str::to_string),
            evidence: ResolutionEvidence {
                kind: ResolutionKind::Custom,
                candidate_count: 1,
                price_consensus: true,
                exact_model_identity: true,
                alias_applied,
                normalized: result.normalized || alias_applied,
                stripped: false,
                subscription_namespace: false,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shared_pricing_is_reloaded_once_it_is_old_and_survives_a_failed_reload() {
        let shared = SharedPricing::const_new(None);
        let load = |ok: bool| async move {
            ok.then(|| {
                PricingService::new_with_custom(
                    CustomPricing::default(),
                    HashMap::new(),
                    HashMap::new(),
                )
            })
            .ok_or_else(|| "offline".to_owned())
        };
        let hour = Duration::from_secs(3600);
        assert!(load_shared(&shared, hour, || load(false)).await.is_err());
        let first = load_shared(&shared, hour, || load(true)).await.unwrap();
        let kept = load_shared(&shared, hour, || load(true)).await.unwrap();
        assert!(Arc::ptr_eq(&first, &kept));
        let failed = load_shared(&shared, Duration::ZERO, || load(false)).await;
        assert!(Arc::ptr_eq(&first, &failed.unwrap()));
        let newer = load_shared(&shared, Duration::ZERO, || load(true)).await;
        assert!(!Arc::ptr_eq(&first, &newer.unwrap()));
    }

    fn model_pricing(input: f64, output: f64) -> ModelPricing {
        ModelPricing {
            input_cost_per_token: Some(input),
            output_cost_per_token: Some(output),
            ..Default::default()
        }
    }

    fn haiku_55_pricing() -> ModelPricing {
        ModelPricing {
            input_cost_per_token: Some(1e-7),
            input_cost_per_token_above_100k_tokens: Some(5e-7),
            output_cost_per_token: Some(5e-7),
            output_cost_per_token_above_100k_tokens: Some(2.5e-6),
            cache_read_input_token_cost: Some(1e-8),
            cache_read_input_token_cost_above_100k_tokens: Some(5e-8),
            cache_creation_input_token_cost: Some(1.25e-7),
            cache_creation_input_token_cost_above_100k_tokens: Some(6.25e-7),
            cache_creation_input_token_cost_above_1hr: Some(2e-7),
            cache_creation_input_token_cost_above_1hr_above_100k_tokens: Some(1e-6),
            ..Default::default()
        }
    }

    fn pricing_row_with_1hr_cache_write_rate() -> ModelPricing {
        ModelPricing {
            input_cost_per_token: Some(1e-05),
            output_cost_per_token: Some(5e-05),
            cache_creation_input_token_cost: Some(1.25e-05),
            cache_creation_input_token_cost_above_1hr: Some(2e-05),
            cache_read_input_token_cost: Some(2.5e-07),
            ..Default::default()
        }
    }

    #[test]
    fn calculate_cost_with_provider_prices_1h_cache_writes_at_the_1hr_rate() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "claude-fable-5-1".to_string(),
            pricing_row_with_1hr_cache_write_rate(),
        );
        let service = PricingService::new(litellm, HashMap::new());
        let usage = TokenBreakdown {
            cache_write: 200_000,
            cache_write_1h: 100_000,
            ..Default::default()
        };

        let cost =
            service.calculate_cost_with_provider("claude-fable-5-1", Some("anthropic"), &usage);

        assert!((cost - 3.25).abs() < 1e-9, "cost was {cost}");
    }

    #[test]
    fn test_calculate_cost_detailed_distinguishes_sources() {
        let mut custom = HashMap::new();
        custom.insert("custom-model".to_string(), model_pricing(0.00001, 0.00002));
        custom.insert("custom-free".to_string(), model_pricing(0.0, 0.0));

        let mut litellm = HashMap::new();
        litellm.insert("catalog-model".to_string(), model_pricing(0.00003, 0.00004));

        let service = PricingService::new_with_custom(
            CustomPricing::from_models(custom),
            litellm,
            HashMap::new(),
        );

        let usage = TokenBreakdown {
            input: 1000,
            output: 1000,
            ..Default::default()
        };

        // Custom model returns EstimateSource::Custom
        let (cost, source) =
            service.calculate_cost_detailed_with_provider("custom-model", None, &usage);
        assert!(cost > 0.0);
        assert_eq!(source, Some(crate::EstimateSource::Custom));

        // Custom free model covering usage returns EstimateSource::Custom with 0 cost
        let (cost, source) =
            service.calculate_cost_detailed_with_provider("custom-free", None, &usage);
        assert_eq!(cost, 0.0);
        assert_eq!(source, Some(crate::EstimateSource::Custom));

        // Catalog model returns EstimateSource::Catalog
        let (cost, source) =
            service.calculate_cost_detailed_with_provider("catalog-model", None, &usage);
        assert!(cost > 0.0);
        assert_eq!(source, Some(crate::EstimateSource::Catalog));

        // Unknown model returns None
        let (cost, source) =
            service.calculate_cost_detailed_with_provider("unknown-model", None, &usage);
        assert_eq!(cost, 0.0);
        assert_eq!(source, None);
    }

    #[test]
    fn detailed_cost_keeps_partial_custom_row_at_zero_instead_of_falling_to_catalog() {
        let mut custom = HashMap::new();
        custom.insert(
            "shared-model".to_string(),
            ModelPricing {
                output_cost_per_token: Some(0.00002),
                ..Default::default()
            },
        );
        let mut litellm = HashMap::new();
        litellm.insert("shared-model".to_string(), model_pricing(0.00003, 0.00004));
        let service = custom_service(custom, litellm, HashMap::new());

        let input_only = TokenBreakdown {
            input: 1000,
            ..Default::default()
        };
        let (cost, source) =
            service.calculate_cost_detailed_with_provider("shared-model", None, &input_only);
        assert_eq!(cost, 0.0);
        assert_eq!(source, None);
        assert_eq!(
            service.calculate_cost_with_provider("shared-model", None, &input_only),
            0.0
        );
    }

    #[test]
    fn detailed_cost_prices_reasoning_tokens() {
        let mut custom = HashMap::new();
        custom.insert("reasoner".to_string(), model_pricing(0.0, 0.00002));
        let service = custom_service(custom, HashMap::new(), HashMap::new());

        let (cost, source) = service.calculate_cost_detailed("reasoner", 0, 0, 0, 0, 1000);
        assert!(cost > 0.0);
        assert_eq!(source, Some(crate::EstimateSource::Custom));
    }

    #[test]
    fn detailed_cost_reports_catalog_for_covered_zero_rate_rows() {
        let mut litellm = HashMap::new();
        litellm.insert("free-model".to_string(), model_pricing(0.0, 0.0));
        let service = PricingService::new(litellm, HashMap::new());
        let usage = TokenBreakdown {
            input: 1000,
            output: 1000,
            ..Default::default()
        };

        let (cost, source) =
            service.calculate_cost_detailed_with_provider("free-model", None, &usage);
        assert_eq!(cost, 0.0);
        assert_eq!(source, Some(crate::EstimateSource::Catalog));
    }

    #[test]
    fn haiku_55_long_context_submission_coverage_rejects_flat_source_rows() {
        let at_boundary = TokenBreakdown {
            input: 100_000,
            output: 1,
            ..Default::default()
        };
        let above_boundary = TokenBreakdown {
            input: 100_001,
            output: 1,
            ..Default::default()
        };

        let litellm = PricingService::new(
            HashMap::from([("claude-haiku-5-5".into(), haiku_55_pricing())]),
            HashMap::new(),
        );
        for alias in ["claude-haiku-5-5-high", "claude-haiku-5.5-low"] {
            assert!(litellm.covers_usage_with_provider(alias, Some("anthropic"), &above_boundary,));
        }

        let mut flat = haiku_55_pricing();
        flat.input_cost_per_token_above_100k_tokens = None;
        flat.output_cost_per_token_above_100k_tokens = None;
        flat.cache_read_input_token_cost_above_100k_tokens = None;
        flat.cache_creation_input_token_cost_above_100k_tokens = None;
        flat.cache_creation_input_token_cost_above_1hr_above_100k_tokens = None;
        let openrouter = PricingService::new(
            HashMap::new(),
            HashMap::from([("anthropic/claude-haiku-5-5".into(), flat)]),
        );
        assert!(openrouter.covers_usage_with_provider(
            "claude-haiku-5-5",
            Some("anthropic"),
            &at_boundary,
        ));
        assert!(!openrouter.covers_usage_with_provider(
            "claude-haiku-5-5",
            Some("anthropic"),
            &above_boundary,
        ));

        let mut models_dev_pricing = haiku_55_pricing();
        models_dev_pricing.cache_creation_input_token_cost_above_1hr = None;
        models_dev_pricing.cache_creation_input_token_cost_above_1hr_above_100k_tokens = None;
        let models_dev = PricingService::new_with_custom_and_models_dev(
            CustomPricing::default(),
            HashMap::new(),
            HashMap::new(),
            HashMap::from([("anthropic/claude-haiku-5-5".into(), models_dev_pricing)]),
        );
        assert!(models_dev.covers_usage_with_provider(
            "claude-haiku-5-5",
            Some("anthropic"),
            &above_boundary,
        ));
        let hourly = TokenBreakdown {
            input: 100_000,
            cache_write: 1,
            cache_write_1h: 1,
            ..Default::default()
        };
        assert!(!models_dev.covers_usage_with_provider(
            "claude-haiku-5-5",
            Some("anthropic"),
            &hourly,
        ));
    }

    #[test]
    fn context_estimate_and_submission_share_long_context_coverage() {
        let mut flat = haiku_55_pricing();
        flat.input_cost_per_token_above_100k_tokens = None;
        flat.output_cost_per_token_above_100k_tokens = None;
        let service = PricingService::new(
            HashMap::new(),
            HashMap::from([("anthropic/claude-haiku-5-5".into(), flat)]),
        );
        let context = PricingContext::explicit("claude-haiku-5-5", Some("anthropic"));
        for (input, covered) in [(100_000, true), (100_001, false)] {
            let usage = TokenBreakdown {
                input,
                output: 1,
                ..Default::default()
            };
            assert_eq!(service.estimate_context(&context, &usage).coverage, covered);
            assert_eq!(service.covers_usage_context(&context, &usage), covered);
        }
    }

    #[test]
    fn scoped_custom_long_context_prices_remain_explicit_whole_row_overrides() {
        let custom = CustomPricing::load_from_str(
            r#"{"provider_overrides":[{"provider_id":"gateway","model_id":"claude-haiku-5-5","pricing":{"input_cost_per_million_tokens":2,"output_cost_per_million_tokens":4}}]}"#,
            std::path::Path::new("test.json"),
        );
        assert!(custom.diagnostics().is_empty());
        let service = PricingService::new_with_custom(custom, HashMap::new(), HashMap::new());
        let context = PricingContext::explicit("claude-haiku-5-5", Some("gateway"));
        let usage = TokenBreakdown {
            input: 100_001,
            output: 1,
            ..Default::default()
        };
        let estimate = service.estimate_context(&context, &usage);
        assert!(estimate.coverage);
        assert!(service.covers_usage_context(&context, &usage));
        assert!((estimate.cost - 0.200006).abs() < 1e-9);
        assert_eq!(
            estimate.selected.unwrap().matched_provider_id.as_deref(),
            Some("gateway")
        );
        assert!(!service.covers_usage_with_provider("claude-haiku-5-5", Some("other"), &usage));
    }

    fn custom_service(
        custom: HashMap<String, ModelPricing>,
        litellm: HashMap<String, ModelPricing>,
        openrouter: HashMap<String, ModelPricing>,
    ) -> PricingService {
        PricingService::new_with_custom(CustomPricing::from_models(custom), litellm, openrouter)
    }

    fn fixture_models_dev() -> HashMap<String, ModelPricing> {
        models_dev::parse_dataset(include_str!("../../tests/fixtures/models_dev_pricing.json"))
            .unwrap()
    }

    fn custom_service_with_models_dev(
        custom: HashMap<String, ModelPricing>,
        litellm: HashMap<String, ModelPricing>,
        openrouter: HashMap<String, ModelPricing>,
        models_dev: HashMap<String, ModelPricing>,
    ) -> PricingService {
        PricingService::new_with_custom_and_models_dev(
            CustomPricing::from_models(custom),
            litellm,
            openrouter,
            models_dev,
        )
    }

    fn all_bucket_usage() -> TokenBreakdown {
        TokenBreakdown {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 1_000_000,
            cache_write_1h: 0,
            reasoning: 0,
        }
    }

    fn assert_retired_anthropic_price(
        model: &str,
        input: f64,
        output: f64,
        cache_read: f64,
        cache_write: f64,
    ) {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = all_bucket_usage();
        let resolved = service
            .resolve_for_usage_with_provider(model, Some("anthropic"), &usage)
            .unwrap_or_else(|| panic!("{model} must retain its archived price"));
        assert_eq!(resolved.source, "Tokscale Archive", "model: {model}");
        assert!(resolved.evidence.is_submission_safe(), "model: {model}");

        let expected = input + output + cache_read + cache_write;
        let actual = service.calculate_cost_with_provider(model, Some("anthropic"), &usage);
        assert!(
            (actual - expected).abs() < 1e-9,
            "model: {model}, expected {expected}, got {actual}"
        );
    }

    #[test]
    fn retired_claude_haiku_4_5_keeps_its_last_known_price() {
        assert_retired_anthropic_price("claude-haiku-4-5", 1.0, 5.0, 0.1, 1.25);
    }

    #[test]
    fn retired_claude_sonnet_4_5_keeps_its_last_known_price() {
        assert_retired_anthropic_price("claude-sonnet-4-5", 3.0, 15.0, 0.3, 3.75);
    }

    #[test]
    fn retired_claude_opus_4_5_keeps_its_last_known_price() {
        assert_retired_anthropic_price("claude-opus-4-5", 5.0, 25.0, 0.5, 6.25);
    }

    #[test]
    fn retired_claude_opus_4_6_keeps_its_last_known_price() {
        assert_retired_anthropic_price("claude-opus-4-6", 5.0, 25.0, 0.5, 6.25);
    }

    #[test]
    fn retired_claude_opus_4_7_keeps_its_last_known_price() {
        assert_retired_anthropic_price("claude-opus-4-7", 5.0, 25.0, 0.5, 6.25);
    }

    #[test]
    fn retired_claude_opus_4_8_keeps_its_last_known_price() {
        assert_retired_anthropic_price("claude-opus-4-8", 5.0, 25.0, 0.5, 6.25);
    }

    /// Zhipu publishes no first-party row to any live dataset -- only the
    /// `z-ai/*` reseller keys -- so a `zhipu` hint resolved as an unverified
    /// guess. The archived first-party tariff ($1.40/$4.40 per 1M, $0.26
    /// cached input, verified 2026-09-03) wins for the publishing endpoint.
    #[test]
    fn zhipu_glm_rates_resolve_first_party_over_reseller_row() {
        fn reseller_row() -> ModelPricing {
            ModelPricing {
                input_cost_per_token: Some(1.4e-6),
                output_cost_per_token: Some(4.4e-6),
                cache_read_input_token_cost: Some(0.26e-6),
                ..Default::default()
            }
        }

        for model in ["glm-5.2", "glm-5.3"] {
            let mut litellm = HashMap::new();
            litellm.insert(format!("openrouter/z-ai/{model}"), reseller_row());
            let service = PricingService::new(litellm, HashMap::new());
            // No published cache-write tariff, so the covered usage carries
            // none; cache-write-bearing usage stays unpriced (pinned below).
            let usage = TokenBreakdown {
                input: 1_000_000,
                output: 1_000_000,
                cache_read: 1_000_000,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            };

            for (provider, test_model, expected_key) in [
                (Some("zhipu"), model.to_string(), format!("zhipu/{model}")),
                (None, format!("zhipu/{model}"), format!("zhipu/{model}")),
                (Some("zai"), model.to_string(), format!("zai/{model}")),
                (None, format!("zai/{model}"), format!("zai/{model}")),
            ] {
                let resolved = service
                    .resolve_for_usage_with_provider(&test_model, provider, &usage)
                    .unwrap_or_else(|| panic!("{test_model} must resolve first-party"));
                assert_eq!(resolved.source, "Tokscale Archive", "model: {test_model}");
                assert_eq!(
                    resolved.matched_key, expected_key,
                    "model: {test_model}, unexpected matched_key"
                );
                assert!(
                    resolved.evidence.is_submission_safe(),
                    "model: {test_model}"
                );
                assert!(
                    service.covers_usage_with_provider(&test_model, provider, &usage),
                    "model: {test_model}"
                );
                let actual = service.calculate_cost_with_provider(&test_model, provider, &usage);
                assert!(
                    (actual - 6.06).abs() < 1e-9,
                    "model: {test_model}, unexpected cost: {actual}"
                );
            }
        }
    }

    /// Zhipu documents cached-input reads but no cache-write tariff, so
    /// cache-write-bearing usage must stay unpriced rather than billed at an
    /// invented rate.
    #[test]
    fn zhipu_cache_write_usage_stays_unpriced() {
        let service = PricingService::new(HashMap::new(), HashMap::new());

        for model in ["glm-5.2", "glm-5.3"] {
            assert!(
                !service.covers_usage_with_provider(model, Some("zhipu"), &all_bucket_usage()),
                "model: {model}"
            );
        }
    }

    /// Xiaomi publishes no first-party row to any live dataset -- only the
    /// `openrouter/xiaomi/*` marketplace key -- so a `xiaomi` hint for
    /// `mimo-v2.5` resolved as an unverified guess. The archived first-party
    /// tariff ($0.14/$0.28 per 1M, $0.0028 cached input, verified 2026-09-03)
    /// wins for the publishing endpoint.
    #[test]
    fn xiaomi_mimo_rate_resolves_first_party_over_marketplace_row() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "openrouter/xiaomi/mimo-v2.5".to_string(),
            ModelPricing {
                input_cost_per_token: Some(0.14e-6),
                output_cost_per_token: Some(0.28e-6),
                cache_read_input_token_cost: Some(0.0028e-6),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        // No published cache-write tariff, so the covered usage carries none.
        let usage = TokenBreakdown {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };

        for (provider, model_id, expected_key) in [
            (Some("xiaomi"), "mimo-v2.5", "xiaomi/mimo-v2.5"),
            (Some("mimo"), "mimo-v2.5", "mimo/mimo-v2.5"),
            (None, "xiaomi/mimo-v2.5", "xiaomi/mimo-v2.5"),
            (None, "mimo/mimo-v2.5", "mimo/mimo-v2.5"),
        ] {
            let resolved = service
                .resolve_for_usage_with_provider(model_id, provider, &usage)
                .expect("mimo-v2.5 must resolve first-party");
            assert_eq!(resolved.source, "Tokscale Archive");
            assert_eq!(resolved.matched_key, expected_key, "unexpected matched key");
            assert!(resolved.evidence.is_submission_safe());
            assert!(service.covers_usage_with_provider(model_id, provider, &usage));
            let actual = service.calculate_cost_with_provider(model_id, provider, &usage);
            assert!((actual - 0.4228).abs() < 1e-9, "unexpected cost: {actual}");
            assert!(
                !service.covers_usage_with_provider(model_id, provider, &all_bucket_usage()),
                "cache-write-bearing usage must stay unpriced: no published tariff"
            );
        }
    }

    /// Tencent publishes no first-party row to any live dataset -- only
    /// `deepinfra/tencent/*` and `crossmodel/tencent/*` reseller keys -- so a
    /// `tencent` hint for `hy3` / `hy4-preview` resolved as an unverified
    /// guess. The archived first-party tariffs (Intl USD sheet, verified
    /// 2026-09-03) win for the publishing endpoint. Each case mirrors the
    /// live reseller shape, exercising the LiteLLM path (hy3) and the
    /// models.dev path (hy4-preview).
    #[test]
    fn tencent_hunyuan_rates_resolve_first_party_over_reseller_rows() {
        fn usage_without_cache_write() -> TokenBreakdown {
            TokenBreakdown {
                input: 1_000_000,
                output: 1_000_000,
                cache_read: 1_000_000,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            }
        }

        let mut litellm = HashMap::new();
        litellm.insert(
            "deepinfra/tencent/Hy3".to_string(),
            ModelPricing {
                input_cost_per_token: Some(0.132e-6),
                output_cost_per_token: Some(0.528e-6),
                cache_read_input_token_cost: Some(0.033e-6),
                ..Default::default()
            },
        );
        let mut models_dev = HashMap::new();
        models_dev.insert(
            "crossmodel/tencent/hy4-preview".to_string(),
            ModelPricing {
                input_cost_per_token: Some(0.834e-6),
                output_cost_per_token: Some(2.501e-6),
                cache_read_input_token_cost: Some(0.042e-6),
                ..Default::default()
            },
        );
        let service = PricingService::new_with_custom_and_models_dev(
            CustomPricing::default(),
            litellm,
            HashMap::new(),
            models_dev,
        );

        for (model, expected_cost) in [("hy3", 0.693), ("hy4-preview", 3.377)] {
            for (test_model, provider, expected_key) in [
                (
                    model.to_string(),
                    Some("tencent"),
                    format!("tencent/{model}"),
                ),
                (
                    model.to_string(),
                    Some("hunyuan"),
                    format!("hunyuan/{model}"),
                ),
                (format!("tencent/{model}"), None, format!("tencent/{model}")),
                (format!("hunyuan/{model}"), None, format!("hunyuan/{model}")),
            ] {
                let usage = usage_without_cache_write();
                let resolved = service
                    .resolve_for_usage_with_provider(&test_model, provider, &usage)
                    .unwrap_or_else(|| panic!("{test_model} must resolve first-party"));
                assert_eq!(resolved.source, "Tokscale Archive", "model: {test_model}");
                assert_eq!(
                    resolved.matched_key, expected_key,
                    "model: {test_model}, unexpected matched_key"
                );
                assert!(
                    resolved.evidence.is_submission_safe(),
                    "model: {test_model}"
                );
                assert!(
                    service.covers_usage_with_provider(&test_model, provider, &usage),
                    "model: {test_model}"
                );
                let actual = service.calculate_cost_with_provider(&test_model, provider, &usage);
                assert!(
                    (actual - expected_cost).abs() < 1e-9,
                    "model: {test_model}, unexpected cost: {actual}"
                );
                assert!(
                    !service.covers_usage_with_provider(&test_model, provider, &all_bucket_usage()),
                    "model: {test_model}, cache-write-bearing usage must stay unpriced"
                );
            }
        }
    }

    #[test]
    fn retired_claude_sonnet_4_6_keeps_its_last_known_price() {
        assert_retired_anthropic_price("claude-sonnet-4-6", 3.0, 15.0, 0.3, 3.75);
    }

    /// A hosted endpoint publishes its own tariff, so an Anthropic-keyed
    /// archive row may not stand in for one.
    ///
    /// Bedrock shares no provider tag with an `anthropic/` key, so the archive
    /// never answers for it at all -- which is the correct outcome, because the
    /// live datasets price Bedrock's regional Claude rows 10% above first-party
    /// and its GovCloud rows 20% above.
    #[test]
    fn retired_anthropic_price_is_not_offered_to_bedrock() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = all_bucket_usage();

        assert!(service
            .resolve_for_usage_with_provider("claude-opus-4-8", Some("bedrock"), &usage)
            .is_none());
        assert!(!service.covers_usage_with_provider("claude-opus-4-8", Some("bedrock"), &usage));
    }

    /// An embedded provider root authorises the tariff exactly as a hint does.
    ///
    /// A reseller root is not first-party Anthropic, so the archive refuses it
    /// on the qualified id. The outer resolver then peels the unknown vendor
    /// prefix and retries the bare model, which the archive does answer -- but
    /// with nothing naming the publishing endpoint it is ModelPart evidence, so
    /// it is priced for display and never submission-safe.
    #[test]
    fn reseller_rooted_id_gets_an_archive_estimate_but_not_submission_safety() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = all_bucket_usage();

        let resold = service
            .resolve_for_usage_with_provider("openrouter/anthropic/claude-haiku-4.5", None, &usage)
            .expect("the peeled bare id still carries an estimate");
        assert_eq!(resold.source, "Tokscale Archive");
        assert_eq!(
            resold.evidence.submission_safety_gap(),
            Some(lookup::SubmissionSafetyGap::UnverifiedProviderIdentity),
            "a reseller-rooted id must not be submission-safe"
        );

        // The same id under its own root is submission-safe, so the gap above
        // is the reseller segment and not a normalization failure.
        let first_party = service
            .resolve_for_usage_with_provider("anthropic/claude-haiku-4.5", None, &usage)
            .expect("the first-party root must still resolve");
        assert_eq!(first_party.source, "Tokscale Archive");
        assert_eq!(first_party.matched_key, "anthropic/claude-haiku-4-5");
        assert!(first_party.evidence.is_submission_safe());
    }

    /// Vertex canonicalises to `anthropic`, so the archive stays reachable as an
    /// estimate -- but only as an estimate. Reaching a first-party row through a
    /// cross-provider alias proves nothing about what Vertex billed, so the
    /// result must not be submission-safe.
    #[test]
    fn retired_anthropic_price_reaches_vertex_only_as_an_estimate() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = all_bucket_usage();

        for provider in ["vertex", "vertex_ai", "Vertex"] {
            let resolved = service
                .resolve_for_usage_with_provider("claude-opus-4-7", Some(provider), &usage)
                .unwrap_or_else(|| panic!("{provider} should still receive an estimate"));
            assert_eq!(resolved.source, "Tokscale Archive", "provider: {provider}");
            assert_eq!(
                resolved.evidence.submission_safety_gap(),
                Some(lookup::SubmissionSafetyGap::UnverifiedProviderIdentity),
                "provider: {provider} must not be submission-safe"
            );
        }
    }

    #[test]
    fn live_upstream_price_wins_over_the_retired_model_archive() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "anthropic/claude-opus-4-8".to_string(),
            ModelPricing {
                input_cost_per_token: Some(4e-6),
                output_cost_per_token: Some(20e-6),
                cache_read_input_token_cost: Some(4e-7),
                cache_creation_input_token_cost: Some(5e-6),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let usage = all_bucket_usage();

        let resolved = service
            .resolve_for_usage_with_provider("claude-opus-4-8", Some("anthropic"), &usage)
            .expect("live upstream row must resolve");
        assert_eq!(resolved.source, "LiteLLM");
        assert!(
            (service.calculate_cost_with_provider("claude-opus-4-8", Some("anthropic"), &usage,)
                - 29.4)
                .abs()
                < 1e-9
        );
    }

    /// A reseller row that only matches by model part must not shadow the
    /// publishing endpoint's own archived tariff.
    ///
    /// Live LiteLLM keys this as `deepinfra/anthropic/claude-opus-4-8` -- a
    /// nested provider segment, not a first-party root -- so an `anthropic`
    /// hint resolves it as an unverified ModelPart guess while the archive
    /// holds `anthropic/claude-opus-4-8` exactly. The guess used to win by
    /// precedence and the usage submitted at $0.00 with a cost-incomplete
    /// day; the proven row wins now.
    #[test]
    fn unsafe_reseller_row_yields_to_proven_archive() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "deepinfra/anthropic/claude-opus-4-8".to_string(),
            ModelPricing {
                input_cost_per_token: Some(5e-6),
                output_cost_per_token: Some(2.5e-5),
                cache_read_input_token_cost: Some(5e-7),
                cache_creation_input_token_cost: Some(6.25e-6),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let usage = all_bucket_usage();

        let resolved = service
            .resolve_for_usage_with_provider("claude-opus-4-8", Some("anthropic"), &usage)
            .expect("proven archive row must resolve");
        assert_eq!(resolved.source, "Tokscale Archive");
        assert_eq!(resolved.matched_key, "anthropic/claude-opus-4-8");
        assert!(resolved.evidence.is_submission_safe());
        assert!(service.covers_usage_with_provider("claude-opus-4-8", Some("anthropic"), &usage));
        let actual =
            service.calculate_cost_with_provider("claude-opus-4-8", Some("anthropic"), &usage);
        assert!((actual - 36.75).abs() < 1e-9, "unexpected cost: {actual}");
    }

    /// The shared normalizer folds reasoning-effort suffixes, so the archive
    /// needs no suffix stripper of its own.
    #[test]
    fn retired_claude_reasoning_suffix_uses_the_archived_base_price() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = all_bucket_usage();

        let resolved = service
            .resolve_for_usage_with_provider(
                "claude-opus-4-7-thinking-xhigh",
                Some("anthropic"),
                &usage,
            )
            .expect("reasoning suffix must retain the base model price");
        assert_eq!(resolved.source, "Tokscale Archive");
        assert_eq!(resolved.matched_key, "anthropic/claude-opus-4-7");
    }

    /// Regression: the archive may only carry published rates.
    ///
    /// No dataset publishes a tariff for `codex-auto-review` -- LiteLLM,
    /// OpenRouter and models.dev all carry zero `auto-review` keys. Its price
    /// on this path has always been a fuzzy election of a neighbouring
    /// `gpt-5.1-codex-mini` row, which the lookup reports as an estimate.
    /// Archiving that number would stamp it authoritative and let a guess
    /// overwrite real recorded cost on the server, so no such row exists.
    #[test]
    fn codex_auto_review_is_never_served_from_the_archive() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = TokenBreakdown {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };

        let resolved =
            service.resolve_for_usage_with_provider("codex-auto-review", Some("openai"), &usage);
        assert!(
            resolved
                .as_ref()
                .is_none_or(|result| result.source != "Tokscale Archive"),
            "codex-auto-review has no published rate to archive"
        );
        assert!(
            resolved.is_none_or(|result| !result.evidence.is_submission_safe()),
            "an estimated price must never become submission-safe"
        );
    }

    /// Regression: real clients emit dated and suffixed ids, so an archive
    /// matched by bare-string equality would silently miss every model it
    /// exists to cover. The archive must go through the same normalization the
    /// live lookup path applies.
    #[test]
    fn archived_price_survives_the_id_spellings_clients_actually_emit() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = all_bucket_usage();

        for (model, expected_key) in [
            // Anthropic's dated release ids.
            ("claude-haiku-4-5-20251001", "anthropic/claude-haiku-4-5"),
            ("claude-sonnet-4-6-20260115", "anthropic/claude-sonnet-4-6"),
            // Long-context and reasoning-effort suffixes.
            ("claude-opus-4-8[1m]", "anthropic/claude-opus-4-8"),
            (
                "claude-opus-4-7-thinking-xhigh",
                "anthropic/claude-opus-4-7",
            ),
            // Dotted minor versions and an embedded provider root.
            ("claude-haiku-4.5", "anthropic/claude-haiku-4-5"),
            ("anthropic/claude-haiku-4.5", "anthropic/claude-haiku-4-5"),
        ] {
            let resolved = service
                .resolve_for_usage_with_provider(model, Some("anthropic"), &usage)
                .unwrap_or_else(|| panic!("{model} must retain its archived price"));
            assert_eq!(resolved.source, "Tokscale Archive", "model: {model}");
            assert_eq!(resolved.matched_key, expected_key, "model: {model}");
            assert!(resolved.evidence.is_submission_safe(), "model: {model}");
        }
    }

    /// The same Grok request must cost the same whichever dataset priced it.
    ///
    /// xAI documents the >200K rate as request-wide. The upstream `xai/grok-*`
    /// row was billed that way while the built-in Cursor row -- transcribed
    /// from the same published tariff, and keyed bare as `grok-4.6` -- fell
    /// through to progressive billing, halving the cost of a long request.
    #[test]
    fn cursor_grok_long_context_bills_request_wide_like_the_upstream_row() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = TokenBreakdown {
            input: 150_000,
            output: 10_000,
            cache_read: 50_000,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };

        let resolved = service
            .lookup_with_source_and_provider("grok-4.6", None, Some("xai"))
            .expect("the built-in Cursor row prices grok-4.6");
        assert_eq!(resolved.source, "Cursor");
        assert_eq!(resolved.matched_key, "grok-4.6");

        // 210K total crosses the boundary, so every bucket bills at the high
        // rate: 150k*4 + 10k*12 + 50k*1 per million.
        let cost = service.calculate_cost_with_provider("grok-4.6", Some("xai"), &usage);
        assert!(
            (cost - 0.770).abs() < 1e-9,
            "request-wide pricing expected, got {cost}"
        );
    }

    /// Without an xAI hint a bare `grok-*` says nothing about who billed it, so
    /// the request-wide rule must not apply.
    #[test]
    fn an_unhinted_bare_grok_row_keeps_progressive_pricing() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = TokenBreakdown {
            input: 150_000,
            output: 10_000,
            cache_read: 50_000,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };
        let cost = service.calculate_cost_with_provider("grok-4.6", Some("openrouter"), &usage);
        assert!(
            (cost - 0.770).abs() > 1e-9,
            "an unrelated provider hint must not get request-wide pricing: {cost}"
        );
    }

    fn cache_read_usage() -> TokenBreakdown {
        TokenBreakdown {
            input: 1_000_000,
            output: 0,
            cache_read: 1_000_000,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        }
    }

    // Regression: #1013. Submission validation judged bucket coverage against
    // the provider-hinted row alone. For `openai/gpt-5.2-codex` the hint lands
    // on an OpenRouter row with no cache-read rate while the canonical LiteLLM
    // row publishes one, so every Codex session — which always carries cached
    // tokens — was reported as unpriced and aborted the whole submission.
    #[test]
    fn hinted_row_missing_a_cache_rate_still_covers_usage() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "azure/codex-cache-gap".to_string(),
            ModelPricing {
                input_cost_per_token: Some(1.75e-6),
                output_cost_per_token: Some(1.4e-5),
                ..Default::default()
            },
        );
        litellm.insert(
            "codex-cache-gap".to_string(),
            ModelPricing {
                input_cost_per_token: Some(1.75e-6),
                output_cost_per_token: Some(1.4e-5),
                cache_read_input_token_cost: Some(1.75e-7),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let usage = cache_read_usage();

        assert!(service.covers_usage_with_provider("codex-cache-gap", Some("azure"), &usage));
        let cost = service.calculate_cost_with_provider("codex-cache-gap", Some("azure"), &usage);
        assert!((cost - 1.925).abs() < 1e-9, "unexpected cost: {cost}");
    }

    // Regression: #1021, #1035. The unit tests around `covers_usage` pin the
    // row-level rule; this pins the behaviour the issues actually reported,
    // which is a submission aborting. It has to run through `PricingService`
    // because the shortcut is only reached via `resolve_for_usage`, whose
    // `normalize_provider_hint(..).is_none() || covers_usage(..)` condition
    // decides whether a hinted row is consulted at all — reordering that
    // condition would reintroduce the aborted submission while every
    // row-level test kept passing.
    #[test]
    fn a_hinted_all_zero_row_covers_cache_usage_through_the_service() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "kenari/nemotron-free-fixture".to_string(),
            ModelPricing {
                input_cost_per_token: Some(0.0),
                output_cost_per_token: Some(0.0),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let usage = cache_read_usage();

        assert!(
            service.covers_usage_with_provider("nemotron-free-fixture", Some("kenari"), &usage),
            "cache-bearing usage on an all-zero row must not abort the submission"
        );
        let cost =
            service.calculate_cost_with_provider("nemotron-free-fixture", Some("kenari"), &usage);
        assert_eq!(cost, 0.0, "an all-zero row must price at exactly zero");
    }

    // Regression: the provider-hint guard only covers the model-part promotion
    // path. An unaliased `kimi-for-coding/<model>` id IS its own dataset key,
    // so it resolves through the full-key exact branch and was handed
    // `ResolutionKind::Exact`, which is submission-safe by construction. The
    // row publishes explicit 0.0 rates, so `covers_usage` accepted every
    // bucket and real usage submitted to the leaderboard at $0.00. Runs
    // through `PricingService` because the lookup helper alone does not show
    // what submission validation actually asks.
    //
    // The plan rate stays visible for reporting; only its publishability
    // changes. A qualified `moonshotai/*` key in the same dataset must keep
    // its submission-safe exact evidence, so the rule cannot be "the key is
    // qualified" or "the rates are zero".
    #[test]
    fn an_unaliased_kimi_subscription_key_is_not_submission_safe() {
        let models_dev = HashMap::from([
            (
                "kimi-for-coding/k3-unlisted-fixture".to_string(),
                ModelPricing {
                    input_cost_per_token: Some(0.0),
                    output_cost_per_token: Some(0.0),
                    cache_read_input_token_cost: Some(0.0),
                    ..Default::default()
                },
            ),
            (
                "moonshotai/k3-metered-fixture".to_string(),
                ModelPricing {
                    input_cost_per_token: Some(1e-6),
                    output_cost_per_token: Some(2e-6),
                    cache_read_input_token_cost: Some(1e-7),
                    ..Default::default()
                },
            ),
        ]);
        let service = PricingService::new_with_custom_and_models_dev(
            CustomPricing::default(),
            HashMap::new(),
            HashMap::new(),
            models_dev,
        );
        let usage = cache_read_usage();

        for hint in [Some("kimi_for_coding"), Some("moonshot"), None] {
            let subscription = service
                .resolve_for_usage_with_provider(
                    "kimi-for-coding/k3-unlisted-fixture",
                    hint,
                    &usage,
                )
                .expect("the plan rate stays visible for reporting");
            assert_eq!(
                subscription.matched_key, "kimi-for-coding/k3-unlisted-fixture",
                "hint: {hint:?}"
            );
            assert_eq!(
                subscription.evidence.submission_safety_gap(),
                Some(lookup::SubmissionSafetyGap::UnverifiedProviderIdentity),
                "hint: {hint:?}"
            );
            assert!(
                !subscription.evidence.is_submission_safe(),
                "hint: {hint:?}"
            );
            assert!(
                !service.covers_usage_with_provider(
                    "kimi-for-coding/k3-unlisted-fixture",
                    hint,
                    &usage
                ),
                "a subscription-plan row must not authorize a submission, hint: {hint:?}"
            );
            // Reporting keeps the plan rate. The row is excluded from the
            // leaderboard, not dropped from the user's own cost view.
            assert_eq!(
                service.calculate_cost_with_provider(
                    "kimi-for-coding/k3-unlisted-fixture",
                    hint,
                    &usage
                ),
                0.0,
                "hint: {hint:?}"
            );

            let metered = service
                .resolve_for_usage_with_provider("moonshotai/k3-metered-fixture", hint, &usage)
                .expect("Moonshot's own metered row must still price");
            assert_eq!(
                metered.matched_key, "moonshotai/k3-metered-fixture",
                "hint: {hint:?}"
            );
            assert_eq!(
                metered.evidence.submission_safety_gap(),
                None,
                "hint: {hint:?}"
            );
            assert!(
                service.covers_usage_with_provider("moonshotai/k3-metered-fixture", hint, &usage),
                "hint: {hint:?}"
            );
        }
    }

    #[test]
    fn reasonix_uses_the_inferred_upstream_provider_for_pricing() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "deepseek/reasonix-fixture".to_string(),
            ModelPricing {
                input_cost_per_token: Some(2e-6),
                output_cost_per_token: Some(8e-6),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let usage = TokenBreakdown {
            input: 1_000,
            output: 1_000,
            ..Default::default()
        };

        assert!(service.covers_usage_with_provider(
            "opencode/reasonix-fixture",
            Some("deepseek"),
            &usage,
        ));
        assert!(
            (service.calculate_cost_with_provider(
                "opencode/reasonix-fixture",
                Some("deepseek"),
                &usage,
            ) - 0.01)
                .abs()
                < 1e-12
        );
    }

    // The two rows must be the same deal before one lends the other a rate.
    // `azure_ai/grok-code-fast-1` bills $3.50/$17.50 per million with no
    // cache-read rate while the canonical `xai/` row bills $0.20/$1.50 with
    // one; borrowing across them would invent an Azure-base, xAI-cache tariff
    // that neither provider charges.
    #[test]
    fn differently_priced_canonical_row_does_not_lend_its_cache_rate() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "azure/grok-tariff-guard".to_string(),
            ModelPricing {
                input_cost_per_token: Some(3.5e-6),
                output_cost_per_token: Some(1.75e-5),
                ..Default::default()
            },
        );
        litellm.insert(
            "grok-tariff-guard".to_string(),
            ModelPricing {
                input_cost_per_token: Some(2e-7),
                output_cost_per_token: Some(1.5e-6),
                cache_read_input_token_cost: Some(2e-8),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let usage = cache_read_usage();

        assert!(
            !service.covers_usage_with_provider("grok-tariff-guard", Some("azure"), &usage),
            "a differently priced row must not make the usage look priceable"
        );
        let cost = service.calculate_cost_with_provider("grok-tariff-guard", Some("azure"), &usage);
        assert!(
            (cost - 3.5).abs() < 1e-9,
            "the reseller's own rates must be the only ones applied: {cost}"
        );
    }

    // Guard for the fix above: borrowing must never reach a bucket the hinted
    // row already prices, otherwise a reseller row (e.g. `azure_ai/` at a
    // markup over `xai/`) would silently reprice to the author's cheaper rate.
    #[test]
    fn covered_hinted_row_is_not_replaced_by_the_canonical_row() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "azure/marked-up-model".to_string(),
            ModelPricing {
                input_cost_per_token: Some(1e-5),
                cache_read_input_token_cost: Some(1e-6),
                ..Default::default()
            },
        );
        litellm.insert(
            "marked-up-model".to_string(),
            ModelPricing {
                input_cost_per_token: Some(1e-7),
                cache_read_input_token_cost: Some(1e-8),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let usage = cache_read_usage();

        assert!(service.covers_usage_with_provider("marked-up-model", Some("azure"), &usage));
        let cost = service.calculate_cost_with_provider("marked-up-model", Some("azure"), &usage);
        assert!(
            (cost - 11.0).abs() < 1e-9,
            "reseller markup must survive: {cost}"
        );
    }

    // A model nothing can price must still be rejected, so submissions never
    // silently bill genuinely unknown usage at zero.
    #[test]
    fn usage_stays_uncovered_when_no_resolution_prices_the_bucket() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "azure/no-cache-anywhere".to_string(),
            model_pricing(1e-5, 1e-4),
        );
        litellm.insert("no-cache-anywhere".to_string(), model_pricing(1e-6, 1e-5));
        let service = PricingService::new(litellm, HashMap::new());

        assert!(!service.covers_usage_with_provider(
            "no-cache-anywhere",
            Some("azure"),
            &cache_read_usage()
        ));
    }

    #[test]
    fn self_hosted_llama_cpp_usage_is_covered_at_zero_cost() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = TokenBreakdown {
            input: 100,
            output: 50,
            cache_read: 25,
            cache_write: 10,
            cache_write_1h: 0,
            reasoning: 5,
        };

        for provider in ["llama.cpp", "llama.cpp_modal"] {
            assert!(service.covers_usage_with_provider(
                "Qwen3.8-27B-ABLITERATED-Q4_K_M-MTP-Q4_0",
                Some(provider),
                &usage,
            ));
            assert_eq!(
                service.calculate_cost_with_provider(
                    "Qwen3.8-27B-ABLITERATED-Q4_K_M-MTP-Q4_0",
                    Some(provider),
                    &usage,
                ),
                0.0,
            );
        }
    }

    // Custom overrides are exact-only and provider-agnostic, so they must be
    // consulted before any provider-hinted resolution or bucket borrowing.
    #[test]
    fn custom_pricing_decides_coverage_before_any_fallback() {
        let mut custom = HashMap::new();
        custom.insert(
            "custom-covered-model".to_string(),
            ModelPricing {
                input_cost_per_token: Some(1e-6),
                cache_read_input_token_cost: Some(1e-7),
                ..Default::default()
            },
        );
        let service = custom_service(custom, HashMap::new(), HashMap::new());

        assert!(service.covers_usage_with_provider(
            "custom-covered-model",
            Some("azure"),
            &cache_read_usage()
        ));
    }

    #[test]
    fn custom_pricing_override_honours_the_1hr_cache_write_rate() {
        let mut custom = HashMap::new();
        custom.insert(
            "custom-1hr-model".to_string(),
            pricing_row_with_1hr_cache_write_rate(),
        );
        let service = custom_service(custom, HashMap::new(), HashMap::new());
        let usage = TokenBreakdown {
            cache_write: 200_000,
            cache_write_1h: 100_000,
            ..Default::default()
        };

        let cost = service.calculate_cost_with_provider("custom-1hr-model", None, &usage);

        assert!((cost - 3.25).abs() < 1e-9, "cost was {cost}");
    }

    #[test]
    fn litellm_retention_keeps_a_row_whose_only_rate_is_the_1hr_cache_write() {
        // Retention runs on fetched AND cached/degraded catalogs, so a cached
        // hourly-only row that survives the fetch filter must also survive
        // the cached-load filter. Before the fix the cached loader dropped it
        // and entirely-hourly usage priced as $0 (#1374 review).
        let mut data = HashMap::new();
        data.insert(
            "hourly-only-model".to_string(),
            ModelPricing {
                cache_creation_input_token_cost_above_1hr: Some(6e-6),
                ..Default::default()
            },
        );
        data.insert("all-zero-model".to_string(), ModelPricing::default());

        let filtered = PricingService::filter_litellm_data(data);

        assert!(filtered.contains_key("hourly-only-model"));
        assert!(!filtered.contains_key("all-zero-model"));
    }

    // A pricing refresh can finish after the TUI enters its alternate screen.
    // Route the warning through the shared stderr queue so it is printed on
    // exit instead of scrolling the alternate screen and corrupting the frame.
    #[test]
    #[serial_test::serial]
    fn degraded_pricing_warnings_defer_while_the_tui_is_active() {
        let mut tui = crate::tui_signal::TuiActiveGuard::capture();
        tui.set(false);
        let _inherited = crate::tui_signal::take_deferred_stderr_for_test();
        tui.set(true);

        let cached = HashMap::from([("cached-model".to_string(), model_pricing(1e-6, 2e-6))]);
        assert_eq!(
            PricingService::degrade_source(
                "LiteLLM",
                Err("operation timed out".to_string()),
                || Some(cached),
            )
            .len(),
            1
        );
        assert!(PricingService::degrade_source(
            "OpenRouter",
            Err("unreachable".to_string()),
            || None,
        )
        .is_empty());

        let warnings: Vec<String> = crate::tui_signal::take_deferred_stderr_for_test()
            .into_iter()
            .filter(|message| message.contains("pricing fetch failed"))
            .collect();
        assert_eq!(
            warnings,
            [
                "[tokscale] Warning: LiteLLM pricing fetch failed (operation timed out); falling back to the cached copy",
                "[tokscale] Warning: OpenRouter pricing fetch failed (unreachable); continuing with the remaining pricing sources",
            ],
            "the diagnostics must retain their existing text for non-TUI use"
        );

        tui.set(false);
    }

    // Regression: #1002. A LiteLLM fetch failure used to propagate out of
    // fetch_inner, so `tokscale submit` died with "error decoding response
    // body" even though models.dev and openrouter were both reachable and
    // carried usable pricing.
    #[test]
    fn litellm_fetch_failure_is_not_fatal_when_another_source_has_data() {
        let mut models_dev = HashMap::new();
        models_dev.insert("test-model-alpha".to_string(), model_pricing(1e-6, 2e-6));

        let service = PricingService::combine_fetched_sources(
            Err("error decoding response body".to_string()),
            Err("OpenRouter unavailable".to_string()),
            Ok(models_dev),
            // Fresh install, as in the report: nothing cached yet.
            || None,
            || None,
            || None,
            CustomPricing::default(),
        )
        .expect("a LiteLLM failure must not be fatal while another source has pricing");

        let cost = service.calculate_cost("test-model-alpha", 1_000_000, 0, 0, 0, 0);
        assert!(
            (cost - 1.0).abs() < 1e-9,
            "models.dev pricing should still resolve after LiteLLM fails, got {}",
            cost
        );
    }

    // Regression: #1002. The reporter's workaround was hand-populating the
    // cache file. A cached copy older than the 1h TTL must be preferred over
    // dropping LiteLLM entirely, so that workaround keeps working unattended.
    #[test]
    fn litellm_fetch_failure_falls_back_to_stale_cache() {
        let mut cached = HashMap::new();
        cached.insert("test-model-beta".to_string(), model_pricing(3e-6, 4e-6));

        let service = PricingService::combine_fetched_sources(
            Err("error decoding response body".to_string()),
            Err("OpenRouter unavailable".to_string()),
            Ok(HashMap::new()),
            || Some(cached),
            || None,
            || None,
            CustomPricing::default(),
        )
        .expect("a stale LiteLLM cache must keep the service usable");

        let cost = service.calculate_cost("test-model-beta", 1_000_000, 0, 0, 0, 0);
        assert!(
            (cost - 3.0).abs() < 1e-9,
            "stale LiteLLM cache should price the model, got {}",
            cost
        );
    }

    // Regression: models.dev is a degradable source too. Its errors used to be
    // dropped straight to an empty map even though it keeps a cache of its own,
    // so a models.dev outage discarded pricing that was sitting on disk.
    #[test]
    fn models_dev_fetch_failure_falls_back_to_stale_cache() {
        let mut cached = HashMap::new();
        cached.insert("test-model-gamma".to_string(), model_pricing(5e-6, 6e-6));

        let service = PricingService::combine_fetched_sources(
            Ok(HashMap::new()),
            Err("OpenRouter unavailable".to_string()),
            Err("models.dev unreachable".to_string()),
            || None,
            || None,
            || Some(cached),
            CustomPricing::default(),
        )
        .expect("a stale models.dev cache must keep the service usable");

        let cost = service.calculate_cost("test-model-gamma", 1_000_000, 0, 0, 0, 0);
        assert!(
            (cost - 5.0).abs() < 1e-9,
            "stale models.dev cache should price the model, got {}",
            cost
        );
    }

    #[test]
    fn custom_pricing_keeps_service_available_during_dynamic_outage() {
        let mut custom = HashMap::new();
        custom.insert("custom-only".to_string(), model_pricing(3e-6, 4e-6));
        let service = PricingService::combine_fetched_sources(
            Err("error decoding response body: expected f64".to_string()),
            Err("OpenRouter unreachable".to_string()),
            Err("models.dev unreachable".to_string()),
            || None,
            || None,
            || None,
            CustomPricing::from_models(custom),
        )
        .expect("custom pricing should remain usable during an upstream outage");
        assert!(service.lookup_with_source("custom-only", None).is_some());
    }

    #[test]
    fn openrouter_fetch_failure_falls_back_to_stale_cache() {
        let mut cached = HashMap::new();
        cached.insert("openrouter-only".to_string(), model_pricing(7e-6, 8e-6));

        let service = PricingService::combine_fetched_sources(
            Err("LiteLLM unavailable".to_string()),
            Err("OpenRouter unavailable".to_string()),
            Err("models.dev unavailable".to_string()),
            || None,
            || Some(cached),
            || None,
            CustomPricing::default(),
        )
        .expect("a stale OpenRouter cache must keep the service usable");

        assert!(service
            .lookup_with_source("openrouter-only", None)
            .is_some());
    }

    #[test]
    fn models_dev_parses_fixture_prices_per_token() {
        let data = fixture_models_dev();
        let pricing = data.get("openai/gpt-fixture-model").unwrap();

        assert_eq!(pricing.input_cost_per_token, Some(0.00000125));
        assert_eq!(pricing.output_cost_per_token, Some(0.00001));
        assert_eq!(pricing.cache_read_input_token_cost, Some(0.000000125));
        assert_eq!(pricing.cache_creation_input_token_cost, Some(0.000001875));
        assert!(!data.contains_key("openai/missing-output-price"));
    }

    #[test]
    fn models_dev_kunavo_gpt_uses_one_272k_tier_per_request() {
        let cost = serde_json::json!({
            "input": 0.8, "output": 4, "cache_read": 0.04, "cache_write": 1,
            "tiers": [{
                "tier": {"type": "context", "size": 272000},
                "input": 1.6, "output": 6, "cache_read": 0.08, "cache_write": 2
            }]
        });
        let mut bad = cost.clone();
        bad["tiers"][0]["cache_write"] = serde_json::json!(1.5);
        // 0.8 -> 1.2 and 1 -> 1.5 are the same ratio despite per-token rounding.
        let mut fractional = bad.clone();
        fractional["tiers"][0]["input"] = serde_json::json!(1.2);
        let data = models_dev::parse_dataset(
            &serde_json::json!({
                "kunavo": {"models": {
                    "gpt-6-2-sol": {"cost": cost},
                    "gpt-6-2-astra": {"cost": bad},
                    "gpt-6-sol": {"cost": fractional},
                    "gpt-unknown": {"cost": cost}
                }},
                "other": {"models": {"gpt-6-2-sol": {"cost": cost}}}
            })
            .to_string(),
        )
        .unwrap();

        let service = custom_service_with_models_dev(
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            data.clone(),
        );
        let model = "gpt-6-2-sol";
        let provider = Some("kunavo");
        for (input, cache_read, cache_write, expected) in [
            (272_000, 0, 0, 0.2216),
            (272_001, 0, 0, 0.4412016),
            (271_999, 1, 1, 0.44120048),
            (0, 272_000, 0, 0.01488),
            (0, 272_001, 0, 0.02776008),
            (0, 0, 272_001, 0.550002),
        ] {
            let usage = TokenBreakdown {
                input,
                output: 1_000,
                cache_read,
                cache_write,
                ..Default::default()
            };
            let (cost, source) =
                service.calculate_cost_detailed_with_provider(model, provider, &usage);
            assert_eq!(source, Some(crate::EstimateSource::Catalog));
            assert!(
                (cost - expected).abs() < 1e-10,
                "{usage:?}: got {cost}, expected {expected}"
            );
        }

        let usage = TokenBreakdown {
            input: 272_001,
            output: 1_000,
            ..Default::default()
        };
        let (total, _) =
            service.calculate_cost_detailed_for_multi_call_aggregate(model, provider, &usage);
        assert!((total - 0.2216008).abs() < 1e-10);
        // Do not guess the write multiplier, or apply this provider's policy to other rows.
        assert_eq!(
            data["kunavo/gpt-6-sol"].input_cost_per_token_above_272k_tokens,
            Some(1.2e-6)
        );
        for key in [
            "kunavo/gpt-6-2-astra",
            "other/gpt-6-2-sol",
            "kunavo/gpt-unknown",
        ] {
            assert!(data[key].input_cost_per_token_above_272k_tokens.is_none());
        }
    }

    #[test]
    fn models_dev_kunavo_gpt_keeps_base_rates_when_272k_tier_is_unusable() {
        let valid = serde_json::json!({
            "tier": {"type": "context", "size": 272000},
            "input": 1.6, "output": 6, "cache_read": 0.08, "cache_write": 2
        });
        let mut bad_write = valid.clone();
        bad_write["cache_write"] = serde_json::json!(1.5);
        let mut wrong_threshold = valid.clone();
        wrong_threshold["tier"]["size"] = serde_json::json!(200000);
        let mut incomplete = valid.clone();
        incomplete.as_object_mut().unwrap().remove("cache_read");

        for tiers in [
            serde_json::json!([bad_write]),
            serde_json::json!([valid.clone(), valid.clone()]),
            serde_json::json!([incomplete]),
            serde_json::json!([wrong_threshold]),
            serde_json::json!([{"tier": {"type": "context", "size": 100000}}]),
            serde_json::json!([]),
            serde_json::Value::Null,
            valid,
        ] {
            let data = models_dev::parse_dataset(
                &serde_json::json!({
                    "kunavo": {"models": {"gpt-6-2-sol": {"cost": {
                        "input": 0.8, "output": 4, "cache_read": 0.04, "cache_write": 1,
                        "tiers": tiers
                    }}}}
                })
                .to_string(),
            )
            .unwrap();
            let service = custom_service_with_models_dev(
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                data,
            );
            for (input, expected) in [(1_000, 0.00584), (300_000, 0.24504)] {
                let usage = TokenBreakdown {
                    input,
                    output: 1_000,
                    cache_read: 1_000,
                    cache_write: 1_000,
                    ..Default::default()
                };
                let (cost, source) = service.calculate_cost_detailed_with_provider(
                    "gpt-6-2-sol",
                    Some("kunavo"),
                    &usage,
                );
                assert!(
                    (cost - expected).abs() < 1e-10,
                    "{tiers:?}: got {cost}, expected {expected}"
                );
                assert_eq!(source, Some(crate::EstimateSource::Catalog));
            }
        }
    }

    #[test]
    fn models_dev_fills_provider_aware_fallback_prices() {
        let service = custom_service_with_models_dev(
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            fixture_models_dev(),
        );

        let result = service
            .lookup_with_source_and_provider("gpt-fixture-model", None, Some("openai"))
            .unwrap();

        assert_eq!(result.source, "Models.dev");
        assert_eq!(result.matched_key, "openai/gpt-fixture-model");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.00000125));
    }

    #[test]
    fn models_dev_cache_prices_are_used_for_cost_fallback() {
        let service = custom_service_with_models_dev(
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            fixture_models_dev(),
        );
        let usage = TokenBreakdown {
            input: 1_000_000,
            output: 100_000,
            cache_read: 50_000,
            cache_write: 20_000,
            cache_write_1h: 0,
            reasoning: 0,
        };

        let cost =
            service.calculate_cost_with_provider("gpt-fixture-model", Some("openai"), &usage);

        let expected = 1.25 + 1.0 + 0.00625 + 0.0375;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn existing_sources_beat_models_dev_fallback() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gpt-fixture-model".into(),
            model_pricing(0.000002, 0.000008),
        );
        let mut openrouter = HashMap::new();
        openrouter.insert(
            "anthropic/claude-fixture-sonnet".into(),
            model_pricing(0.000004, 0.000016),
        );

        let service = custom_service_with_models_dev(
            HashMap::new(),
            litellm,
            openrouter,
            fixture_models_dev(),
        );

        let litellm_result = service
            .lookup_with_source_and_provider("gpt-fixture-model", None, Some("openai"))
            .unwrap();
        assert_eq!(litellm_result.source, "LiteLLM");
        assert_eq!(litellm_result.pricing.input_cost_per_token, Some(0.000002));

        let openrouter_result = service
            .lookup_with_source_and_provider("claude-fixture-sonnet", None, Some("anthropic"))
            .unwrap();
        assert_eq!(openrouter_result.source, "OpenRouter");
        assert_eq!(
            openrouter_result.pricing.input_cost_per_token,
            Some(0.000004)
        );
    }

    #[test]
    fn models_dev_respects_forced_source_boundaries() {
        let service = custom_service_with_models_dev(
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            fixture_models_dev(),
        );

        assert!(service
            .lookup_with_source_and_provider("gpt-fixture-model", Some("litellm"), Some("openai"))
            .is_none());
        assert!(service
            .lookup_with_source_and_provider(
                "gpt-fixture-model",
                Some("openrouter"),
                Some("openai")
            )
            .is_none());

        let result = service
            .lookup_with_source_and_provider(
                "gpt-fixture-model",
                Some("models.dev"),
                Some("openai"),
            )
            .unwrap();
        assert_eq!(result.source, "Models.dev");
    }

    #[test]
    fn custom_override_beats_models_dev_fallback() {
        let mut custom = HashMap::new();
        custom.insert(
            "gpt-fixture-model".into(),
            model_pricing(0.000009, 0.000018),
        );

        let service = custom_service_with_models_dev(
            custom,
            HashMap::new(),
            HashMap::new(),
            fixture_models_dev(),
        );

        let result = service
            .lookup_with_source_and_provider("gpt-fixture-model", None, Some("openai"))
            .unwrap();

        assert_eq!(result.source, "Custom");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.000009));
    }

    #[test]
    fn test_filter_excludes_github_copilot() {
        let mut data = HashMap::new();
        data.insert(
            "github_copilot/gpt-5.3-codex".into(),
            ModelPricing::default(),
        );
        data.insert("github_copilot/gpt-4o".into(), ModelPricing::default());
        data.insert(
            "gpt-5.2".into(),
            ModelPricing {
                input_cost_per_token: Some(0.00000175),
                ..Default::default()
            },
        );
        data.insert(
            "openai/gpt-5.2".into(),
            ModelPricing {
                output_cost_per_token: Some(0.000014),
                ..Default::default()
            },
        );
        data.insert(
            "tier-only".into(),
            ModelPricing {
                input_cost_per_token_above_272k_tokens: Some(0.00001),
                ..Default::default()
            },
        );

        let filtered = PricingService::filter_litellm_data(data);
        assert!(!filtered.contains_key("github_copilot/gpt-5.3-codex"));
        assert!(!filtered.contains_key("github_copilot/gpt-4o"));
        assert!(filtered.contains_key("gpt-5.2"));
        assert!(filtered.contains_key("openai/gpt-5.2"));
        assert!(!filtered.contains_key("tier-only"));
    }

    #[test]
    fn test_cursor_returns_pricing_when_not_in_upstream() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("gpt-5.3-codex", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.00000175));
        assert_eq!(result.pricing.output_cost_per_token, Some(0.000014));
        assert_eq!(result.pricing.cache_read_input_token_cost, Some(1.75e-7));
    }

    #[test]
    fn test_cursor_yields_to_litellm_exact() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gpt-5.3-codex".into(),
            ModelPricing {
                input_cost_per_token: Some(0.002),
                output_cost_per_token: Some(0.016),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let result = service.lookup_with_source("gpt-5.3-codex", None).unwrap();
        assert_eq!(result.source, "LiteLLM");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.002));
    }

    #[test]
    fn test_cursor_yields_to_openrouter_prefix() {
        let mut openrouter = HashMap::new();
        openrouter.insert(
            "openai/gpt-5.3-codex".into(),
            ModelPricing {
                input_cost_per_token: Some(0.003),
                output_cost_per_token: Some(0.012),
                ..Default::default()
            },
        );
        let service = PricingService::new(HashMap::new(), openrouter);
        let result = service.lookup_with_source("gpt-5.3-codex", None).unwrap();
        assert_eq!(result.source, "OpenRouter");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.003));
    }

    #[test]
    fn test_cursor_skipped_when_force_source_set() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        assert!(service
            .lookup_with_source("gpt-5.3-codex", Some("litellm"))
            .is_none());
        assert!(service
            .lookup_with_source("gpt-5.3-codex", Some("openrouter"))
            .is_none());
    }

    #[test]
    fn test_cursor_matches_after_version_normalization() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("gpt-5-3-codex", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "gpt-5.3-codex");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.00000175));
    }

    #[test]
    fn test_cursor_matches_provider_prefixed_input() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service
            .lookup_with_source("openai/gpt-5.3-codex", None)
            .unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "gpt-5.3-codex");
    }

    #[test]
    fn test_cursor_provider_prefix_yields_to_upstream() {
        let mut openrouter = HashMap::new();
        openrouter.insert(
            "openai/gpt-5.3-codex".into(),
            ModelPricing {
                input_cost_per_token: Some(0.003),
                output_cost_per_token: Some(0.012),
                ..Default::default()
            },
        );
        let service = PricingService::new(HashMap::new(), openrouter);
        let result = service
            .lookup_with_source("openai/gpt-5.3-codex", None)
            .unwrap();
        assert_eq!(result.source, "OpenRouter");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.003));
    }

    #[test]
    fn test_cursor_matches_via_suffix_stripping() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service
            .lookup_with_source("gpt-5.3-codex-high", None)
            .unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "gpt-5.3-codex");
    }

    #[test]
    fn test_cursor_calculate_cost() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let cost = service.calculate_cost("gpt-5.3-codex", 1_000_000, 100_000, 0, 0, 0);
        let expected = 1_000_000.0 * 0.00000175 + 100_000.0 * 0.000014;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_returns_pricing_for_composer_1() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("Composer 1", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer 1");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.00000125));
        assert_eq!(result.pricing.output_cost_per_token, Some(0.00001));
        assert_eq!(result.pricing.cache_read_input_token_cost, Some(1.25e-7));
    }

    #[test]
    fn test_cursor_calculate_cost_for_composer_1() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let cost = service.calculate_cost("Composer 1", 1_000_000, 100_000, 50_000, 0, 0);
        let expected = 1_000_000.0 * 0.00000125 + 100_000.0 * 0.00001 + 50_000.0 * 1.25e-7;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_returns_pricing_for_hyphenated_composer_1() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("composer-1", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer-1");
    }

    #[test]
    fn test_cursor_returns_pricing_for_composer_1_5() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("Composer 1.5", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer 1.5");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.0000035));
        assert_eq!(result.pricing.output_cost_per_token, Some(0.0000175));
        assert_eq!(result.pricing.cache_read_input_token_cost, Some(3.5e-7));
    }

    #[test]
    fn test_cursor_calculate_cost_for_composer_1_5() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let cost = service.calculate_cost("Composer 1.5", 1_000_000, 100_000, 50_000, 0, 0);
        let expected = 1_000_000.0 * 0.0000035 + 100_000.0 * 0.0000175 + 50_000.0 * 3.5e-7;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_returns_pricing_for_hyphenated_composer_1_5() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("composer-1.5", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer-1.5");
    }

    #[test]
    fn test_cursor_returns_pricing_for_composer_2() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("composer-2", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer-2");
        assert_eq!(result.pricing.input_cost_per_token, Some(5e-7));
        assert_eq!(result.pricing.output_cost_per_token, Some(2.5e-6));
        assert_eq!(result.pricing.cache_read_input_token_cost, Some(2e-7));
        // Cursor documents cache creation as FREE for the Composer 2 family.
        // Some(0.0) and None compute the same cost, but only Some(0.0)
        // makes covers_usage accept cache_write usage for submission.
        assert_eq!(result.pricing.cache_creation_input_token_cost, Some(0.0));
    }

    #[test]
    fn test_cursor_returns_pricing_for_composer_2_spaced() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("Composer 2", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer 2");
    }

    #[test]
    fn test_cursor_returns_pricing_for_composer_2_fast() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("composer-2-fast", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer-2-fast");
        assert_eq!(result.pricing.input_cost_per_token, Some(1.5e-6));
        assert_eq!(result.pricing.output_cost_per_token, Some(7.5e-6));
        assert_eq!(result.pricing.cache_read_input_token_cost, Some(3.5e-7));
        // Cursor documents cache creation as FREE for the Composer 2 family.
        // Some(0.0) and None compute the same cost, but only Some(0.0)
        // makes covers_usage accept cache_write usage for submission.
        assert_eq!(result.pricing.cache_creation_input_token_cost, Some(0.0));
    }

    #[test]
    fn test_cursor_returns_pricing_for_composer_2_fast_spaced() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("Composer 2 Fast", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer 2 fast");
    }

    #[test]
    fn test_cursor_calculate_cost_for_composer_2() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let cost = service.calculate_cost("composer-2", 1_000_000, 100_000, 50_000, 0, 0);
        let expected = 1_000_000.0 * 5e-7 + 100_000.0 * 2.5e-6 + 50_000.0 * 2e-7;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_calculate_cost_composer_2_cache_write_free() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let with_write = service.calculate_cost("composer-2", 0, 0, 0, 500_000, 0);
        let without_write = service.calculate_cost("composer-2", 0, 0, 0, 0, 0);
        assert!((with_write - without_write).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_calculate_cost_for_composer_2_fast() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let cost = service.calculate_cost("composer-2-fast", 1_000_000, 100_000, 50_000, 0, 0);
        let expected = 1_000_000.0 * 1.5e-6 + 100_000.0 * 7.5e-6 + 50_000.0 * 3.5e-7;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_calculate_cost_composer_2_fast_cache_write_free() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let with_write = service.calculate_cost("composer-2-fast", 0, 0, 0, 500_000, 0);
        let without_write = service.calculate_cost("composer-2-fast", 0, 0, 0, 0, 0);
        assert!(
            (with_write - without_write).abs() < 1e-10,
            "Cache creation should be free for Composer 2 Fast"
        );
    }

    #[test]
    fn test_cursor_returns_pricing_for_composer_2_5() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("composer-2.5", None).unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer-2.5");
        assert_eq!(result.pricing.input_cost_per_token, Some(5e-7));
        assert_eq!(result.pricing.output_cost_per_token, Some(2.5e-6));
        assert_eq!(result.pricing.cache_read_input_token_cost, Some(2e-7));
        // Cursor documents cache creation as FREE for the Composer 2 family.
        // Some(0.0) and None compute the same cost, but only Some(0.0)
        // makes covers_usage accept cache_write usage for submission.
        assert_eq!(result.pricing.cache_creation_input_token_cost, Some(0.0));
    }

    #[test]
    fn test_cursor_returns_pricing_for_composer_2_5_fast() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service
            .lookup_with_source("composer-2.5-fast", None)
            .unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer-2.5-fast");
        assert_eq!(result.pricing.input_cost_per_token, Some(1.5e-6));
        assert_eq!(result.pricing.output_cost_per_token, Some(7.5e-6));
        assert_eq!(result.pricing.cache_read_input_token_cost, Some(3.5e-7));
        // Cursor documents cache creation as FREE for the Composer 2 family.
        // Some(0.0) and None compute the same cost, but only Some(0.0)
        // makes covers_usage accept cache_write usage for submission.
        assert_eq!(result.pricing.cache_creation_input_token_cost, Some(0.0));
    }

    #[test]
    fn test_grok_composer_2_5_fast_uses_composer_2_5_fast_override() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service
            .lookup_with_source("grok-composer-2.5-fast", None)
            .unwrap();
        assert_eq!(result.source, "Cursor");
        assert_eq!(result.matched_key, "composer-2.5-fast");
        assert_eq!(result.pricing.input_cost_per_token, Some(1.5e-6));
        assert_eq!(result.pricing.output_cost_per_token, Some(7.5e-6));
        assert_eq!(result.pricing.cache_read_input_token_cost, Some(3.5e-7));

        let cost =
            service.calculate_cost("grok-composer-2.5-fast", 1_000_000, 100_000, 50_000, 0, 0);
        let expected = 1_000_000.0 * 1.5e-6 + 100_000.0 * 7.5e-6 + 50_000.0 * 3.5e-7;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_calculate_cost_for_composer_2_5() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let cost = service.calculate_cost("composer-2.5", 1_000_000, 100_000, 50_000, 0, 0);
        let expected = 1_000_000.0 * 5e-7 + 100_000.0 * 2.5e-6 + 50_000.0 * 2e-7;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_calculate_cost_composer_2_5_cache_write_free() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let with_write = service.calculate_cost("composer-2.5", 0, 0, 0, 500_000, 0);
        let without_write = service.calculate_cost("composer-2.5", 0, 0, 0, 0, 0);
        assert!((with_write - without_write).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_calculate_cost_for_composer_2_5_fast() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let cost = service.calculate_cost("composer-2.5-fast", 1_000_000, 100_000, 50_000, 0, 0);
        let expected = 1_000_000.0 * 1.5e-6 + 100_000.0 * 7.5e-6 + 50_000.0 * 3.5e-7;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn test_cursor_calculate_cost_composer_2_5_fast_cache_write_free() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let with_write = service.calculate_cost("composer-2.5-fast", 0, 0, 0, 500_000, 0);
        let without_write = service.calculate_cost("composer-2.5-fast", 0, 0, 0, 0, 0);
        assert!(
            (with_write - without_write).abs() < 1e-10,
            "Cache creation should be free for Composer 2.5 Fast"
        );
    }

    #[test]
    fn test_cursor_composer_lookup_case_insensitive() {
        let service = PricingService::new(HashMap::new(), HashMap::new());

        let lower = service.lookup_with_source("composer 1", None);
        let upper = service.lookup_with_source("COMPOSER 1", None);
        let mixed = service.lookup_with_source("Composer 1", None);

        assert!(lower.is_some(), "lowercase should resolve");
        assert!(upper.is_some(), "UPPERCASE should resolve");
        assert!(mixed.is_some(), "Mixed Case should resolve");

        assert_eq!(
            lower.unwrap().pricing.input_cost_per_token,
            upper.unwrap().pricing.input_cost_per_token
        );
    }

    /// Regression: Composer 2's cache creation is documented FREE, but it was
    /// encoded as `None` ("rate unknown"), so `covers_usage` reported the row
    /// as not covering any usage with cache_write and submission excluded it.
    /// The cost is unchanged either way — `compute_cost` reads an absent rate
    /// as 0.0 — so this is purely about the coverage verdict.
    #[test]
    fn cursor_documented_free_cache_creation_covers_cache_write_usage() {
        let overrides = PricingService::build_cursor_overrides();
        let usage = crate::TokenBreakdown {
            input: 1_000,
            output: 500,
            cache_read: 200,
            cache_write: 300,
            ..Default::default()
        };

        let composer2 = overrides.get("composer-2").expect("composer-2 override");
        assert_eq!(composer2.cache_creation_input_token_cost, Some(0.0));
        assert!(
            composer2.covers_usage(&usage),
            "documented-free cache creation must count as covered"
        );

        // Composer 1 has no documented cache-creation rate, so it stays unknown
        // rather than being guessed at zero. Excluding it is the honest answer.
        let composer1 = overrides.get("composer-1").expect("composer-1 override");
        assert_eq!(composer1.cache_creation_input_token_cost, None);
        assert!(!composer1.covers_usage(&usage));
    }

    #[test]
    fn test_sakana_returns_pricing_for_fugu_ultra() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service.lookup_with_source("fugu-ultra", None).unwrap();
        assert_eq!(result.source, "Sakana");
        assert_eq!(result.matched_key, "fugu-ultra");
        assert_eq!(result.pricing.input_cost_per_token, Some(5e-6));
        assert_eq!(result.pricing.output_cost_per_token, Some(3e-5));
        assert_eq!(result.pricing.cache_read_input_token_cost, Some(5e-7));
        assert_eq!(result.pricing.cache_creation_input_token_cost, None);
        // >272K tier fields are populated (compute_cost reads them).
        assert_eq!(
            result.pricing.input_cost_per_token_above_272k_tokens,
            Some(1e-5)
        );
        assert_eq!(
            result.pricing.output_cost_per_token_above_272k_tokens,
            Some(4.5e-5)
        );
        assert_eq!(
            result.pricing.cache_read_input_token_cost_above_272k_tokens,
            Some(1e-6)
        );
    }

    #[test]
    fn test_sakana_calculate_cost_for_fugu_ultra() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        // Stay under the 272K threshold so only base rates apply.
        let cost = service.calculate_cost("fugu-ultra", 100_000, 10_000, 50_000, 0, 0);
        let expected = 100_000.0 * 5e-6 + 10_000.0 * 3e-5 + 50_000.0 * 5e-7;
        assert!((cost - expected).abs() < 1e-10);
    }

    #[test]
    fn test_sakana_yields_to_litellm_exact() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "fugu-ultra".into(),
            ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let result = service.lookup_with_source("fugu-ultra", None).unwrap();
        assert_eq!(result.source, "LiteLLM");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.001));
    }

    #[test]
    fn test_sakana_does_not_price_bare_fugu() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        // Bare `fugu` is a router/orchestrator — deliberately unpriced by Sakana.
        let result = service.lookup_with_source("fugu", None);
        assert!(
            result.as_ref().is_none_or(|r| r.source != "Sakana"),
            "bare `fugu` must not resolve to a Sakana price"
        );
    }

    #[test]
    fn test_sakana_resolves_dated_fugu_ultra_alias() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let result = service
            .lookup_with_source("fugu-ultra-20260615", None)
            .unwrap();
        assert_eq!(result.source, "Sakana");
        assert_eq!(result.matched_key, "fugu-ultra");
        assert_eq!(result.pricing.input_cost_per_token, Some(5e-6));
    }

    #[test]
    #[serial_test::serial]
    fn test_from_cached_datasets_returns_none_when_both_sources_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut env = crate::paths::test_env::EnvGuard::capture(&["TOKSCALE_CONFIG_DIR"]);
        env.set("TOKSCALE_CONFIG_DIR", temp.path());
        assert!(PricingService::from_cached_datasets(None, None, None).is_none());
    }

    #[test]
    fn test_from_cached_datasets_filters_subscription_only_litellm_entries() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "github_copilot/gpt-5.3-codex".into(),
            ModelPricing {
                input_cost_per_token: Some(0.0),
                ..Default::default()
            },
        );
        litellm.insert(
            "gpt-5.2".into(),
            ModelPricing {
                input_cost_per_token: Some(0.00000175),
                ..Default::default()
            },
        );

        let service = PricingService::from_cached_datasets(Some(litellm), None, None).unwrap();

        assert!(service
            .lookup_with_source("github_copilot/gpt-5.3-codex", Some("litellm"))
            .is_none());
        assert!(service
            .lookup_with_source("gpt-5.2", Some("litellm"))
            .is_some());
    }

    #[test]
    fn test_from_cached_datasets_uses_models_dev_when_other_sources_missing() {
        let service =
            PricingService::from_cached_datasets(None, None, Some(fixture_models_dev())).unwrap();

        let result = service
            .lookup_with_source_and_provider("gpt-fixture-model", None, Some("openai"))
            .unwrap();

        assert_eq!(result.source, "Models.dev");
        assert_eq!(result.matched_key, "openai/gpt-fixture-model");
    }

    #[test]
    fn custom_override_wins_over_litellm() {
        let mut custom = HashMap::new();
        custom.insert("gpt-4o".into(), model_pricing(0.000002, 0.000008));
        let mut litellm = HashMap::new();
        litellm.insert("gpt-4o".into(), model_pricing(0.00001, 0.00003));

        let service = custom_service(custom, litellm, HashMap::new());
        let result = service.lookup_with_source("gpt-4o", None).unwrap();

        assert_eq!(result.source, "Custom");
        assert_eq!(result.matched_key, "gpt-4o");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.000002));
    }

    #[test]
    fn custom_override_wins_over_openrouter() {
        let mut custom = HashMap::new();
        custom.insert("grok-code".into(), model_pricing(0.000002, 0.000008));
        let mut openrouter = HashMap::new();
        openrouter.insert("x-ai/grok-code".into(), model_pricing(0.00001, 0.00003));

        let service = custom_service(custom, HashMap::new(), openrouter);
        let result = service.lookup_with_source("grok-code", None).unwrap();

        assert_eq!(result.source, "Custom");
        assert_eq!(result.matched_key, "grok-code");
        assert_eq!(result.pricing.output_cost_per_token, Some(0.000008));
    }

    #[test]
    fn custom_override_respects_force_source() {
        let mut custom = HashMap::new();
        custom.insert("gpt-4o".into(), model_pricing(0.000002, 0.000008));
        let mut litellm = HashMap::new();
        litellm.insert("gpt-4o".into(), model_pricing(0.00001, 0.00003));
        let mut openrouter = HashMap::new();
        openrouter.insert("openai/gpt-4o".into(), model_pricing(0.000003, 0.000012));

        let service = custom_service(custom, litellm, openrouter);

        let litellm_result = service
            .lookup_with_source("gpt-4o", Some("litellm"))
            .unwrap();
        assert_eq!(litellm_result.source, "LiteLLM");
        assert_eq!(litellm_result.pricing.input_cost_per_token, Some(0.00001));

        let openrouter_result = service
            .lookup_with_source("gpt-4o", Some("openrouter"))
            .unwrap();
        assert_eq!(openrouter_result.source, "OpenRouter");
        assert_eq!(
            openrouter_result.pricing.input_cost_per_token,
            Some(0.000003)
        );

        let custom_result = service
            .lookup_with_source("gpt-4o", Some("custom"))
            .unwrap();
        assert_eq!(custom_result.source, "Custom");
        assert_eq!(custom_result.pricing.input_cost_per_token, Some(0.000002));
    }

    #[test]
    fn custom_force_source_does_not_fall_through_on_miss() {
        let mut litellm = HashMap::new();
        litellm.insert("gpt-4o".into(), model_pricing(0.0000025, 0.00001));

        let service = custom_service(HashMap::new(), litellm, HashMap::new());

        assert!(service
            .lookup_with_source("gpt-4o", Some("custom"))
            .is_none());
    }

    #[test]
    fn custom_override_raw_match_wins() {
        let mut custom = HashMap::new();
        custom.insert(
            "accounts/fireworks/routers/kimi-k2p6-turbo".into(),
            model_pricing(0.000002, 0.000008),
        );
        let mut litellm = HashMap::new();
        litellm.insert("kimi-k2.6".into(), model_pricing(0.00000095, 0.000004));

        let service = custom_service(custom, litellm, HashMap::new());
        let result = service
            .lookup_with_source("accounts/fireworks/routers/kimi-k2p6-turbo", None)
            .unwrap();

        assert_eq!(result.source, "Custom");
        assert_eq!(
            result.matched_key,
            "accounts/fireworks/routers/kimi-k2p6-turbo"
        );
        assert_eq!(result.pricing.input_cost_per_token, Some(0.000002));
    }

    #[test]
    fn custom_override_normalized_match_wins() {
        let mut custom = HashMap::new();
        custom.insert("kimi-k2p6".into(), model_pricing(0.00000095, 0.000004));
        let mut litellm = HashMap::new();
        litellm.insert("gpt-4-turbo".into(), model_pricing(0.00001, 0.00003));

        let service = custom_service(custom, litellm, HashMap::new());
        let result = service
            .lookup_with_source("accounts/fireworks/models/kimi-k2p6", None)
            .unwrap();

        assert_eq!(result.source, "Custom");
        assert_eq!(result.matched_key, "kimi-k2p6");
        assert_eq!(result.pricing.output_cost_per_token, Some(0.000004));
    }

    #[test]
    fn custom_override_raw_beats_normalized() {
        let mut custom = HashMap::new();
        custom.insert("kimi-k2p6-turbo".into(), model_pricing(0.000001, 0.000004));
        custom.insert(
            "accounts/fireworks/models/kimi-k2p6-turbo".into(),
            model_pricing(0.000002, 0.000008),
        );

        let service = custom_service(custom, HashMap::new(), HashMap::new());
        let result = service
            .lookup_with_source("accounts/fireworks/models/kimi-k2p6-turbo", None)
            .unwrap();

        assert_eq!(
            result.matched_key,
            "accounts/fireworks/models/kimi-k2p6-turbo"
        );
        assert_eq!(result.pricing.input_cost_per_token, Some(0.000002));
    }

    #[test]
    fn custom_override_skips_fuzzy_chain() {
        let mut custom = HashMap::new();
        custom.insert("kimi-k2p6-turbo".into(), model_pricing(0.000002, 0.000008));

        let service = custom_service(custom, HashMap::new(), HashMap::new());

        assert!(service
            .lookup_with_source("my-kimi-k2p6-turbo", None)
            .is_none());
    }

    #[test]
    fn no_custom_falls_through_to_litellm() {
        let mut litellm = HashMap::new();
        litellm.insert("gpt-4o".into(), model_pricing(0.0000025, 0.00001));

        let service = custom_service(HashMap::new(), litellm, HashMap::new());
        let result = service.lookup_with_source("gpt-4o", None).unwrap();

        assert_eq!(result.source, "LiteLLM");
        assert_eq!(result.pricing.input_cost_per_token, Some(0.0000025));
    }

    #[test]
    fn custom_calculate_cost_uses_override() {
        let mut custom = HashMap::new();
        custom.insert(
            "accounts/fireworks/routers/kimi-k2p6-turbo".into(),
            model_pricing(0.000002, 0.000008),
        );
        let mut litellm = HashMap::new();
        litellm.insert(
            "accounts/fireworks/routers/kimi-k2p6-turbo".into(),
            model_pricing(0.00001, 0.00003),
        );

        let service = custom_service(custom, litellm, HashMap::new());
        let cost = service.calculate_cost(
            "accounts/fireworks/routers/kimi-k2p6-turbo",
            1_000_000,
            100_000,
            0,
            0,
            0,
        );

        let expected = 1_000_000.0 * 0.000002 + 100_000.0 * 0.000008;
        assert!((cost - expected).abs() < 1e-10);
    }

    /// A custom entry keyed by the normalized model name still prices a raw
    /// synthetic id, and provenance has to say the match came from that
    /// normalized key rather than from the id as written.
    #[test]
    fn custom_match_through_synthetic_normalization_reports_normalized_provenance() {
        let service = custom_service(
            HashMap::from([("glm-4.7".to_string(), model_pricing(0.000001, 0.000002))]),
            HashMap::new(),
            HashMap::new(),
        );

        let normalized = service
            .lookup_with_source("hf:zai-org/GLM-4.7", None)
            .expect("the normalized custom key prices the synthetic id");
        assert_eq!(normalized.source, "Custom");
        assert_eq!(normalized.matched_key, "glm-4.7");
        assert!(
            normalized.evidence.normalized,
            "a match reached through synthetic-model normalization is normalized"
        );
        assert!(normalized.evidence.is_submission_safe());

        // The raw key is untouched: only the fallback path is normalized.
        let raw = service
            .lookup_with_source("glm-4.7", None)
            .expect("the custom key still matches as written");
        assert_eq!(raw.matched_key, "glm-4.7");
        assert!(!raw.evidence.normalized);
    }

    #[test]
    fn cross_provider_model_part_price_remains_an_estimate_only() {
        let service = PricingService::new(
            HashMap::new(),
            HashMap::from([(
                "vendor/atlas-chat".to_string(),
                model_pricing(0.000001, 0.000002),
            )]),
        );
        let usage = TokenBreakdown {
            input: 100,
            output: 50,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };

        let resolution = service
            .lookup_with_source("atlas-chat", None)
            .expect("lenient reporting keeps the model-part estimate visible");
        assert_eq!(resolution.matched_key, "vendor/atlas-chat");
        assert_eq!(resolution.evidence.kind, ResolutionKind::ModelPart);
        assert!(!resolution.evidence.is_submission_safe());
        assert!(service.calculate_cost_with_provider("atlas-chat", None, &usage) > 0.0);
        assert!(!service.covers_usage_with_provider("atlas-chat", None, &usage));
    }

    #[test]
    fn provider_prefix_and_cross_endpoint_aliases_remain_estimates_only() {
        let service = PricingService::new(
            HashMap::from([
                (
                    "anthropic/atlas-chat".to_string(),
                    model_pricing(0.000001, 0.000002),
                ),
                (
                    "vertex_ai/vertex-chat".to_string(),
                    model_pricing(0.000003, 0.000006),
                ),
                (
                    "vertex_ai/accounts/anthropic/models/vertex-chat".to_string(),
                    model_pricing(0.000003, 0.000006),
                ),
            ]),
            HashMap::from([(
                "vertex_ai/accounts/anthropic/models/vertex-chat".to_string(),
                model_pricing(0.000003, 0.000006),
            )]),
        );
        let usage = TokenBreakdown {
            input: 100,
            output: 50,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };

        let prefixed = service
            .lookup_with_source_and_provider("atlas-chat", None, Some("synthetic"))
            .expect("the provider-prefix estimate remains visible");
        assert_eq!(prefixed.evidence.kind, ResolutionKind::ProviderPrefix);
        assert!(!prefixed.evidence.is_submission_safe());
        assert!(!service.covers_usage_with_provider("atlas-chat", Some("synthetic"), &usage));

        let aliased = service
            .lookup_with_source_and_provider("vertex-chat", None, Some("anthropic"))
            .expect("the cross-endpoint alias estimate remains visible");
        assert_eq!(aliased.evidence.kind, ResolutionKind::ModelPart);
        assert!(!aliased.evidence.is_submission_safe());
        assert!(!service.covers_usage_with_provider("vertex-chat", Some("anthropic"), &usage));

        assert!(
            service.calculate_cost_with_provider("atlas-chat", Some("synthetic"), &usage) > 0.0
        );
        assert!(
            service.calculate_cost_with_provider("vertex-chat", Some("anthropic"), &usage) > 0.0
        );

        for source in [None, Some("litellm"), Some("openrouter")] {
            let scoped = service
                .lookup_with_source_and_provider(
                    "accounts/anthropic/models/vertex-chat",
                    source,
                    Some("anthropic"),
                )
                .unwrap_or_else(|| {
                    panic!("the {source:?} scoped cross-endpoint alias remains visible")
                });
            assert_eq!(scoped.evidence.kind, ResolutionKind::ModelPart);
            assert!(!scoped.evidence.is_submission_safe());
        }
        assert!(!service.covers_usage_with_provider(
            "accounts/anthropic/models/vertex-chat",
            Some("anthropic"),
            &usage,
        ));
    }

    #[test]
    fn ambiguous_fuzzy_price_remains_visible_but_does_not_cover_submission() {
        let litellm = HashMap::from([
            (
                "vendor-a/atlas-chat-preview".into(),
                model_pricing(0.000001, 0.000002),
            ),
            (
                "vendor-b/atlas-chat-beta".into(),
                model_pricing(0.000003, 0.000006),
            ),
        ]);
        let service = PricingService::new(litellm, HashMap::new());
        let usage = TokenBreakdown {
            input: 100,
            output: 50,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };

        let resolution = service
            .lookup_with_source("atlas-chat", None)
            .expect("lenient reporting keeps the estimated price visible");
        assert!(!resolution.evidence.is_submission_safe());
        assert!(service.calculate_cost_with_provider("atlas-chat", None, &usage) > 0.0);
        assert!(!service.covers_usage_with_provider("atlas-chat", None, &usage));
    }

    /// Regression: an archived row is one model's own last published tariff,
    /// not a family price, so the generic suffix stripper must not reach it.
    ///
    /// `mimo-v2.5-pro` (the id the MiMo Code fixture records), `glm-5.3-flash`
    /// and `hy3-instruct` are SKUs no vendor page prices. Peeling the trailing
    /// segment and answering from the base model's archived row billed them at
    /// a neighbouring model's rate and -- under that vendor's own hint --
    /// stamped the result submission-safe, which would publish a made-up
    /// price. With no dataset row of their own they stay unpriced, exactly as
    /// they were before the archive carried these vendors.
    #[test]
    fn unknown_sku_suffix_never_reaches_the_archive() {
        let service = PricingService::new(HashMap::new(), HashMap::new());
        let usage = TokenBreakdown {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };

        for (model, provider) in [
            ("mimo-v2.5-pro", Some("xiaomi")),
            ("mimo-v2.5-pro", Some("mimo")),
            ("glm-5.2-air", Some("zhipu")),
            ("glm-5.2-flash", Some("zhipu")),
            ("glm-5.2-x", Some("zhipu")),
            ("glm-5.2-thinking", Some("zhipu")),
            ("glm-5.3-air", Some("zhipu")),
            ("glm-5.3-flash", Some("zhipu")),
            ("hy3-instruct", Some("tencent")),
            ("hy3-instruct", Some("hunyuan")),
        ] {
            assert!(
                service
                    .resolve_for_usage_with_provider(model, provider, &usage)
                    .is_none(),
                "model: {model}, an unknown SKU has no archived rate of its own"
            );
            assert!(
                !service.covers_usage_with_provider(model, provider, &usage),
                "model: {model}, a suffix-eroded price must never become submission-safe"
            );
        }

        // The base SKUs the archive does carry keep resolving: the guard
        // refuses eroded candidates, not the archive.
        for (model, provider) in [
            ("mimo-v2.5", Some("xiaomi")),
            ("glm-5.2", Some("zhipu")),
            ("hy3", Some("tencent")),
        ] {
            let resolved = service
                .resolve_for_usage_with_provider(model, provider, &usage)
                .unwrap_or_else(|| panic!("{model} must keep its archived price"));
            assert_eq!(resolved.source, "Tokscale Archive", "model: {model}");
            assert!(resolved.evidence.is_submission_safe(), "model: {model}");
        }
    }

    /// Regression: the guard declines the ARCHIVE for an eroded candidate, not
    /// the whole lookup. Filtering the composed result instead threw the live
    /// row away with it: inside `lookup_auto` the archive substitutes itself
    /// for an unverified upstream hit, so the marketplace row that prices
    /// `mimo-v2.5-pro` was already gone by the time the filter saw the source,
    /// and merely ADDING an archive row dropped every MiMo Code session to $0.
    #[test]
    fn suffix_eroded_sku_keeps_its_live_dataset_price() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "openrouter/xiaomi/mimo-v2.5".to_string(),
            ModelPricing {
                input_cost_per_token: Some(0.14e-6),
                output_cost_per_token: Some(0.28e-6),
                cache_read_input_token_cost: Some(0.0028e-6),
                ..Default::default()
            },
        );
        let service = PricingService::new(litellm, HashMap::new());
        let usage = TokenBreakdown {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };

        // `mimo-v2.5-pro` under a `mimo` hint is verbatim what the MiMo Code
        // parser records, and the marketplace row is the only live key for it.
        let resolved = service
            .resolve_for_usage_with_provider("mimo-v2.5-pro", Some("mimo"), &usage)
            .expect("the marketplace row must keep pricing the unknown -pro SKU");
        assert_eq!(resolved.source, "LiteLLM");
        assert_eq!(resolved.matched_key, "openrouter/xiaomi/mimo-v2.5");
        assert!(service.calculate_cost_with_provider("mimo-v2.5-pro", Some("mimo"), &usage) > 0.0);

        // The id the archive does carry still takes the first-party tariff.
        let base = service
            .resolve_for_usage_with_provider("mimo-v2.5", Some("mimo"), &usage)
            .expect("mimo-v2.5 must resolve first-party");
        assert_eq!(base.source, "Tokscale Archive");
    }
}

/// Identity inputs remain separate all the way from parser to chosen rate.
#[derive(Debug, Clone, Copy)]
pub struct PricingContext<'a> {
    pub raw_model: &'a str,
    pub model: &'a str,
    pub billing_provider: Option<&'a str>,
    pub upstream_hint: Option<&'a str>,
    pub service_tier: Option<&'a str>,
    /// The usage row sums more than one model request. Full-request tiers
    /// (xAI 200K, OpenAI 272K, Haiku 5.5 100K) are selected per request, so
    /// an aggregate prices at the base rates; the service-tier multiplier
    /// still applies.
    pub multi_call_aggregate: bool,
}

impl<'a> PricingContext<'a> {
    pub fn explicit(model: &'a str, provider: Option<&'a str>) -> Self {
        Self {
            raw_model: model,
            model,
            billing_provider: provider,
            upstream_hint: provider,
            service_tier: None,
            multi_call_aggregate: false,
        }
    }

    fn multiplier(&self, selected: &LookupResult) -> f64 {
        let openai = self
            .upstream_hint
            .and_then(crate::provider_identity::canonical_provider)
            .as_deref()
            == Some("openai");
        let tier = self.service_tier.is_some_and(|tier| {
            tier.trim().eq_ignore_ascii_case("priority") || tier.trim().eq_ignore_ascii_case("fast")
        });
        let normalized_fast = crate::has_openai_gpt_fast_suffix(self.raw_model)
            && selected.evidence.normalized
            && !crate::has_openai_gpt_fast_suffix(&selected.matched_key);
        if openai && (tier || normalized_fast) {
            2.0
        } else {
            1.0
        }
    }
}

#[derive(Debug, Clone)]
pub struct PricingEstimate {
    pub cost: f64,
    pub coverage: bool,
    pub effective_multiplier: f64,
    pub selected: Option<LookupResult>,
}

impl PricingEstimate {
    /// Classify the selected rate that actually produced this estimate. A zero
    /// without covered usage is not evidence that pricing succeeded.
    pub(crate) fn source(&self, usage: &TokenBreakdown) -> Option<EstimateSource> {
        let selected = self.selected.as_ref()?;
        (self.cost > 0.0 || (usage.total() > 0 && self.coverage)).then_some(
            if selected.source == "Custom" {
                EstimateSource::Custom
            } else {
                EstimateSource::Catalog
            },
        )
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PricingExplanation {
    pub client: String,
    pub model_id: String,
    pub raw_model_id: String,
    pub provider_id: String,
    pub billing_provider_id: Option<String>,
    pub billing_identity: crate::sessions::BillingIdentity,
    pub price_source: Option<String>,
    pub scope: &'static str,
    pub matched_model_id: Option<String>,
    pub matched_provider_id: Option<String>,
    pub normalized: bool,
    pub alias_applied: bool,
    pub rate_basis: &'static str,
    pub effective_multiplier: f64,
    pub final_estimate: f64,
    pub coverage: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncovered_buckets: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submission_safety_gap: Option<lookup::SubmissionSafetyGap>,
    pub estimate_status: crate::sessions::EstimateStatus,
}

/// A display example from a bare model identifier, never a configured path.
fn display_model_id(raw_model: &str) -> Option<String> {
    let label = raw_model.trim();
    if label.is_empty()
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return None;
    }

    let mut id = label[..label.len().min(64)].to_owned();
    if id.len() < label.len() {
        id.push_str("...");
    }
    Some(id)
}

/// Renders the warning's single emission, named by the caller's [`Once`] so
/// tests can drive it with a local flag instead of resetting process state.
fn warn_incomplete_pricing_once(raw_model: &str, fired: &std::sync::Once) {
    fired.call_once(|| {
        let example = display_model_id(raw_model)
            .map(|id| format!(" Example affected model id: {id}."))
            .unwrap_or_default();
        crate::tui_signal::emit_or_defer_stderr(format!(
            "tokscale: some usage is partial, unpriced, or has stale pricing; cost totals may be incomplete.{example} Run `tokscale pricing explain --json --no-spinner` for local billing-channel details."
        ));
    });
}

/// Reports incomplete local totals without contaminating JSON stdout. The
/// process emits this warning once; the one emission names the triggering
/// model id as a bounded example (#1768) so `$0.00` cannot read as "free",
/// while `tokscale pricing explain --json` remains the authoritative per-row
/// list.
pub fn warn_incomplete_pricing(raw_model: &str) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    warn_incomplete_pricing_once(raw_model, &WARNED);
}

#[cfg(test)]
mod incomplete_pricing_warning_tests {
    use super::*;

    fn drain_warnings() -> Vec<String> {
        crate::tui_signal::take_deferred_stderr_for_test()
            .into_iter()
            .filter(|message| message.contains("some usage is partial, unpriced"))
            .collect()
    }

    /// Test scaffolding: quiet TUI-deferred mode with an empty queue, restored
    /// on drop. Emissions are driven through a local [`Once`], so no
    /// process-global warning state is read or reset here.
    fn fresh_warning_scope() -> crate::tui_signal::TuiActiveGuard {
        let mut tui = crate::tui_signal::TuiActiveGuard::capture();
        tui.set(false);
        let _cleared = drain_warnings();
        tui.set(true);
        tui
    }

    #[test]
    #[serial_test::serial]
    fn unpriced_warning_names_the_triggering_model_once() {
        let mut tui = fresh_warning_scope();

        let fired = std::sync::Once::new();
        warn_incomplete_pricing_once("dfmodel", &fired);
        warn_incomplete_pricing_once("qfmodel", &fired);

        let warnings = drain_warnings();
        assert_eq!(warnings.len(), 1, "the warning must stay a single emission");
        assert!(
            warnings[0].contains("Example affected model id: dfmodel."),
            "the one emission must name the triggering model id, got: {}",
            warnings[0]
        );
        assert!(
            !warnings[0].contains("qfmodel"),
            "the example is the first observed id, not a registry"
        );

        tui.set(false);
    }

    #[test]
    #[serial_test::serial]
    fn unpriced_warning_truncates_oversized_model_ids() {
        let mut tui = fresh_warning_scope();

        let long_id = "m".repeat(100);
        warn_incomplete_pricing_once(&long_id, &std::sync::Once::new());

        let warnings = drain_warnings();
        assert_eq!(warnings.len(), 1);
        let capped = format!("Example affected model id: {}...", "m".repeat(64));
        assert!(
            warnings[0].contains(&capped),
            "the id must be length-capped, got: {}",
            warnings[0]
        );
        assert!(
            !warnings[0].contains(&"m".repeat(65)),
            "nothing past the cap may leak"
        );

        tui.set(false);
    }

    #[test]
    #[serial_test::serial]
    fn unpriced_warning_falls_back_to_the_generic_line_for_blank_ids() {
        let mut tui = fresh_warning_scope();

        warn_incomplete_pricing_once("   ", &std::sync::Once::new());

        let warnings = drain_warnings();
        assert_eq!(warnings.len(), 1);
        assert!(
            !warnings[0].contains("Example affected model id"),
            "an unrenderable id must not produce a garbage example, got: {}",
            warnings[0]
        );
        assert!(
            warnings[0].contains("Run `tokscale pricing explain --json --no-spinner`"),
            "the explain hint must survive the fallback"
        );

        tui.set(false);
    }

    #[test]
    fn display_model_id_caps_long_ids_without_leaking_the_tail() {
        let long_id = "m".repeat(100);
        assert_eq!(
            display_model_id(&long_id),
            Some(format!("{}...", "m".repeat(64)))
        );
    }

    #[test]
    fn display_model_id_rejects_multiline_control_and_blank_labels() {
        assert_eq!(display_model_id("   "), None);
        assert_eq!(display_model_id("a\nb"), None);
        assert_eq!(display_model_id("a\tb"), None);
        assert_eq!(display_model_id("\u{7}"), None);
    }

    #[test]
    fn display_model_id_rejects_path_like_and_url_like_strings() {
        assert_eq!(display_model_id("/Users/someone/transcript.jsonl"), None);
        assert_eq!(display_model_id(r"\\server\\share"), None);
        assert_eq!(display_model_id(r"C:\\Users\\someone"), None);
        assert_eq!(display_model_id("back\\slash"), None);
        assert_eq!(display_model_id("https://models.example/id"), None);
    }

    #[test]
    fn display_model_id_prints_bare_labels_without_path_components() {
        assert_eq!(
            display_model_id("slot.name_1-a"),
            Some("slot.name_1-a".into())
        );
        assert_eq!(display_model_id("private/models/local-model"), None);
        assert_eq!(display_model_id("C:relative-path"), None);
    }
}
