use ccusage_core::{
    TimestampMs, TokenUsageRaw,
    cost::{
        EntryPrice, EntryPricing, PriceTable, price_entry, price_entry_on_route,
        price_resolved_usage,
    },
    pricing::{
        BillingRoute, PricingHandle, PricingMap, direct_billing_vendor, host_billing_vendor,
        unlabeled_model,
    },
};

const UNKNOWN_PROVIDERS: &[&str] = &["", "unknown"];

// NOTE(2026-11-21, #2226): Agents log one host under several names: models.dev's `google-vertex` (https://models.dev/providers/google-vertex), LiteLLM's `vertex_ai` (https://docs.litellm.ai/docs/providers/vertex) and the shorter `vertex`. They all name Vertex AI, a host with its own listing, so they fold to LiteLLM's ID before an adapter builds a `provider/model` candidate or a billing route.
const HOST_ALIASES: &[(&str, &[&str])] = &[(
    "vertex_ai",
    &[
        "vertex",
        "vertex_ai",
        "vertexai",
        "google_vertex",
        "google_vertex_ai",
    ],
)];

/// The catalogue's provider ID for a logged name of a cloud host, such as
/// `vertex_ai` for `google-vertex`, or `None` when the name is not a known
/// host alias. Case, `-` and `_` do not matter.
pub fn host_provider(logged: &str) -> Option<&'static str> {
    let logged = logged.trim().to_ascii_lowercase().replace('-', "_");
    HOST_ALIASES
        .iter()
        .find(|(_, aliases)| aliases.contains(&logged.as_str()))
        .map(|(provider, _)| *provider)
}

/// Billing route for a provider ID recorded by an agent.
///
/// `Direct` names the vendor that billed the request itself, so that vendor's
/// dated schedules apply. `Foreign` means another provider billed it, so no
/// schedule does. `None` means the record does not name a provider, and the
/// caller keeps the inferred behavior.
pub fn billing_route(provider: Option<&str>) -> Option<BillingRoute> {
    let provider = provider?;
    let provider = host_provider(provider)
        .unwrap_or(provider)
        .trim()
        .to_ascii_lowercase()
        .replace('_', "-");
    if UNKNOWN_PROVIDERS.contains(&provider.as_str()) {
        return None;
    }
    Some(
        direct_billing_vendor(&provider)
            .map(BillingRoute::Direct)
            .or_else(|| host_billing_vendor(&provider).map(BillingRoute::Host))
            .unwrap_or(BillingRoute::Foreign),
    )
}

/// Prices an entry on the route its recorded provider implies.
///
/// A record with no provider keeps the inferred pricing behavior.
pub fn price_entry_for_provider<'a>(
    entry: EntryPricing<'a>,
    provider: Option<&str>,
    pricing: PriceTable<'_>,
) -> EntryPrice<'a> {
    match pricing
        .map_for_entry(entry.stored_cost)
        .and_then(|_| billing_route(provider))
    {
        Some(route) => price_entry_on_route(entry, route, pricing),
        None => price_entry(entry, pricing),
    }
}

/// Private grouping keys for the billing report. Only apply *after* native
/// replay removal, pricing and deduplication. Normal reports retain raw names.
pub fn split_providers() -> bool {
    ccusage_core::cli::environment::Environment::current()
        .var_os("CCUSAGE_BILLING_GROUPS")
        .as_deref()
        == Some(std::ffi::OsStr::new("v1"))
}

/// Verified zero-price windows in UTC. The aliases were temporary previews,
/// not evidence about the prices of their successors.
pub fn free_preview(provider: &str, model: &str, when: ccusage_core::TimestampMs) -> bool {
    let window = match (provider, model) {
        // Confirmed OpenCode free model IDs, restricted to observed UTC days.
        // https://models.opencode.ai/providers/opencode/
        ("opencode", "qwen3.6-plus-free") => 1775347200000..1775433600000,
        ("opencode-zen", "deepseek-v4-flash-free") => 1785888000000..1785974400000,
        // August 22 through 26, 2026. https://openrouter.ai/stealth/ox-alpha
        ("opencode-go" | "opencode-go-worker", "ox-alpha-free")
        | ("openrouter", "stealth/ox-alpha") => 1_787_356_800_000..1_787_788_800_000,
        // September 16 and 17, 2026. https://openrouter.ai/stealth/union-alpha
        ("openrouter-retaining", "stealth/union-alpha") => 1_789_516_800_000..1_789_689_600_000,
        _ => return false,
    };
    window.contains(&when.as_millis())
}

/// Preserve configured prices and any recorded payment. A zero with no
/// corroborating provider/model/time evidence must remain unpriced.
pub fn finish_stored_entry(
    mut entry: ccusage_core::LoadedEntry,
    provider: Option<&str>,
) -> ccusage_core::LoadedEntry {
    if entry.missing_pricing_model.is_some()
        && entry.recorded_cost == Some(0.0)
        && provider
            .zip(entry.model.as_deref())
            .is_some_and(|(p, m)| free_preview(p, m, entry.timestamp))
    {
        entry.missing_pricing_model = None;
    }
    if split_providers() {
        group_entry(&mut entry, provider);
    }
    entry
}

/// A JSON tuple keeps arbitrary provider and model identifiers unambiguous.
/// The billing command removes this internal key before display.
pub fn group_entry(entry: &mut ccusage_core::LoadedEntry, provider: Option<&str>) {
    let basis = if entry.missing_pricing_model.is_some() {
        "unpriced"
    } else if entry.cost == 0.0
        && provider
            .zip(entry.model.as_deref())
            .is_some_and(|(p, m)| free_preview(p, unlabeled_model(m), entry.timestamp))
    {
        "free_preview"
    } else if entry.stored_cost.is_some() && entry.cost == 0.0 {
        "stored_zero"
    } else if entry.stored_cost.is_some() {
        "stored"
    } else {
        "estimate"
    };
    if let Ok(key) = serde_json::to_string(&(provider, &entry.model, basis)) {
        entry.model = Some(key);
    }
}

struct CachedHandle {
    scope: Option<String>,
    variant: Option<&'static str>,
    model: String,
    handle: Option<PricingHandle>,
}

/// Per-worker cache of resolved [`PricingHandle`] values.
#[derive(Default)]
pub struct ModelPriceCache {
    entries: Vec<CachedHandle>,
}

impl ModelPriceCache {
    #[cfg(any(test, feature = "testing"))]
    pub fn cached_models(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|entry| entry.model.as_str())
            .collect()
    }

    pub fn price_request(
        &mut self,
        key: (&str, Option<&str>, Option<&'static str>),
        usage: TokenUsageRaw,
        reasoning_tokens: u64,
        timestamp: TimestampMs,
        pricing: PriceTable<'_>,
        resolve: &mut dyn FnMut(&PricingMap) -> Option<PricingHandle>,
    ) -> (f64, Option<String>, bool) {
        let Some(map) = pricing.map_for_entry(None) else {
            return (0.0, None, false);
        };
        let (model, scope, variant) = key;
        let handle = if let Some(entry) = self.entries.iter().find(|entry| {
            entry.model == model && entry.variant == variant && entry.scope.as_deref() == scope
        }) {
            entry.handle
        } else {
            let handle = resolve(map);
            self.entries.push(CachedHandle {
                scope: scope.map(str::to_owned),
                variant,
                model: model.to_owned(),
                handle,
            });
            handle
        };
        let usage = TokenUsageRaw {
            output_tokens: usage.output_tokens.saturating_add(reasoning_tokens),
            ..usage
        };
        let (cost, missing_model) = price_resolved_usage(model, usage, timestamp, handle.as_ref());
        (
            cost,
            missing_model,
            handle.is_some_and(|handle| handle.is_estimate()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_preview_requires_the_exact_provider_and_date() {
        use ccusage_core::TimestampMs;
        let aug = TimestampMs::from_millis(1_787_630_400_000);
        assert!(free_preview("openrouter", "stealth/ox-alpha", aug));
        assert!(free_preview("opencode-go", "ox-alpha-free", aug));
        assert!(!free_preview("openrouter", "ox-alpha-free", aug));
        assert!(!free_preview(
            "opencode-go",
            "ox-alpha-free",
            TimestampMs::UNIX_EPOCH
        ));
        assert!(!free_preview("opencode", "qwen3.6-plus-free", aug));
    }

    #[test]
    fn a_free_preview_is_recognized_under_any_agent_label() {
        for label in ["", "[pi] ", "[omp] "] {
            let timestamp = ccusage_core::TimestampMs::from_millis(1_787_630_400_000);
            let mut entry = ccusage_core::LoadedEntry {
                usage: ccusage_core::TokenUsageRaw::default(),
                message_id: None,
                version: None,
                recorded_cost: Some(0.0),
                timestamp,
                date: ccusage_core::cli::IsoDate::parse("2026-08-25").unwrap(),
                project: "p".into(),
                session_id: "s".into(),
                project_path: "p".into(),
                cost: 0.0,
                extra_total_tokens: 0,
                credits: None,
                message_count: None,
                model: Some(format!("{label}stealth/ox-alpha")),
                usage_limit_reset_time: None,
                missing_pricing_model: None,
                estimated_pricing: false,
                stored_cost: Some(0.0),
            };
            group_entry(&mut entry, Some("openrouter"));
            let key = entry.model.unwrap();
            assert!(key.ends_with("\"free_preview\"]"), "{key}");
        }
    }

    #[test]
    fn every_vertex_spelling_is_the_vertex_host() {
        for logged in [
            "vertex",
            "vertex_ai",
            "vertex-ai",
            "Vertex-AI",
            "google-vertex",
            "google_vertex",
        ] {
            assert_eq!(host_provider(logged), Some("vertex_ai"), "{logged}");
            assert_eq!(
                billing_route(Some(logged)),
                Some(BillingRoute::Host("google")),
                "{logged}"
            );
        }
        for logged in ["google", "gemini", "openrouter"] {
            assert_eq!(host_provider(logged), None, "{logged}");
        }
    }

    #[test]
    fn direct_vendor_ids_keep_their_own_schedule() {
        for (provider, vendor) in [
            ("deepseek", "deepseek"),
            ("DeepSeek", "deepseek"),
            ("deepseek-official", "deepseek"),
            ("deepseek_account", "deepseek"),
            ("google", "google"),
            ("gemini", "google"),
        ] {
            assert_eq!(
                billing_route(Some(provider)),
                Some(BillingRoute::Direct(vendor)),
                "{provider}"
            );
        }
    }

    #[test]
    fn a_vendors_own_provider_id_names_that_vendor() {
        assert_eq!(
            billing_route(Some("anthropic")),
            Some(BillingRoute::Direct("anthropic"))
        );
        assert_eq!(
            billing_route(Some("Anthropic")),
            Some(BillingRoute::Direct("anthropic"))
        );
        assert_eq!(
            billing_route(Some("xai")),
            Some(BillingRoute::Direct("xai"))
        );
        assert_eq!(
            billing_route(Some("XAI")),
            Some(BillingRoute::Direct("xai"))
        );
        assert_eq!(
            billing_route(Some("openai")),
            Some(BillingRoute::Direct("openai"))
        );
        assert_eq!(
            billing_route(Some("OpenAI")),
            Some(BillingRoute::Direct("openai"))
        );
        for provider in ["openai-codex", "openai_codex", "OpenAI-Codex"] {
            assert_eq!(
                billing_route(Some(provider)),
                Some(BillingRoute::Direct("openai")),
                "{provider}"
            );
        }
    }

    #[test]
    fn third_party_and_unknown_provider_ids() {
        for provider in [
            "openrouter",
            "bedrock",
            "github-copilot",
            "fireworks_ai",
            "alibaba",
        ] {
            assert_eq!(
                billing_route(Some(provider)),
                Some(BillingRoute::Foreign),
                "{provider}"
            );
        }
        for provider in [None, Some(""), Some("  "), Some("unknown")] {
            assert_eq!(billing_route(provider), None, "{provider:?}");
        }
    }

    #[test]
    fn model_price_cache_separates_scope_and_variant_and_skips_display_lookups() {
        ccusage_test_support::install_pricing_snapshots();
        let mut pricing = PricingMap::default();
        pricing.load_json(
            r#"{
                "m-a":{"input_cost_per_token":1.0,"output_cost_per_token":1.0},
                "m-b":{"input_cost_per_token":2.0,"output_cost_per_token":2.0}
            }"#,
        );
        let usage = TokenUsageRaw {
            input_tokens: 10,
            ..TokenUsageRaw::default()
        };
        let mut cache = ModelPriceCache::default();
        let mut lookups = 0_usize;
        for _ in 0..3 {
            let (cost, _, _) = cache.price_request(
                ("m", Some("s1"), Some("v1")),
                usage,
                0,
                TimestampMs::UNIX_EPOCH,
                PriceTable::Calculate(&pricing),
                &mut |map| {
                    lookups += 1;
                    map.find_handle("m-a")
                },
            );
            assert_eq!(cost, 10.0);
        }
        assert_eq!(lookups, 1);

        let (cost, _, _) = cache.price_request(
            ("m", Some("s1"), Some("v2")),
            usage,
            0,
            TimestampMs::UNIX_EPOCH,
            PriceTable::Calculate(&pricing),
            &mut |map| {
                lookups += 1;
                map.find_handle("m-b")
            },
        );
        assert_eq!(cost, 20.0);
        assert_eq!(lookups, 2);

        let (display_cost, missing, estimated) = cache.price_request(
            ("m", None, None),
            usage,
            0,
            TimestampMs::UNIX_EPOCH,
            PriceTable::Display,
            &mut |_| {
                lookups += 1;
                None
            },
        );
        assert_eq!(
            (display_cost, missing, estimated, lookups),
            (0.0, None, false, 2)
        );
    }
}
