# Billing-channel custom pricing

`custom-pricing.json` keeps its original `models` object for global rules. The optional top-level `provider_overrides` array contains `{ "provider_id": "vertex", "model_id": "claude-sonnet-4", "pricing": { "input_cost_per_million_tokens": 2, "output_cost_per_million_tokens": 10 } }` entries. See the [complete example](../examples/custom-pricing.json) and [repository schema](../schemas/custom-pricing.schema.json). The schema is a repository file; no hosted schema URL is promised.

## Identity and selection contract

Billing identity is a log-declared channel label, separate from the attribution provider used for grouping and upstream searches. Explicit record/session fields and verified hosted channels can establish it. A model's vendor does not. Missing, blank and `unknown` identities cannot match scoped rules. This distinguishes labels in logs, not verified merchants, accounts, API keys or endpoints. Two endpoints recorded under the same label cannot be separated.

Provider matching trims outer whitespace and lowercases ASCII characters, comparing the entire result. `vertex` is distinct from `anthropic`; `gateway-a` from `gateway_a`; `openrouter/google` from `google`. Numeric IDs are valid. No provider alias registry is used. Model keys retain the existing case-insensitive matching.

Custom precedence is fixed:

1. Exact raw model in the matching billing scope
2. Exact raw model in global `models`
3. Synthetic-normalized model in the matching billing scope
4. Synthetic-normalized model in global `models`

Only existing synthetic normalization is used in those four steps. A `full_request_272k` override is eligible only at step 1; a normalized match skips that row entirely. As a backward-compatibility exception after all four miss, a model already normalized by its parser may reach an old global rule; this is marked `aliasApplied` and never broadens scoped rules. Otherwise the existing upstream provider-aware resolver runs. Unknown billing identity may use global or upstream estimates. A selected custom rule is a whole row: missing cache rates cannot come from a global rule or another billing scope.

## Rates, zero and current estimates

All custom prices are USD base rates, per token or per million tokens. Each dimension accepts one unit form, not both; values must be finite and nonnegative. New scoped rate objects reject null and unknown fields, while `notes` and `source` metadata are allowed and never fetched. Global legacy metadata stays compatible, but unknown global fields whose names look like rates (`cost`, `price`, `pricing`, or `rate`) are rejected so a misspelled rate cannot silently produce a partial estimate. All existing token buckets and threshold dimensions remain available.

Zero is an explicit valid rate, distinct from no matching rule. Existing complete-free pricing policy remains unchanged. A provider-reported amount, including zero, always wins over estimates. Estimated history is recalculated using the current process's configuration and current loaded price tables; restarting after edits applies new rates. Paid → free → paid changes replace old estimates. Removed/missing prices cannot leave stale money in current totals. Partial estimates are marked incomplete; stale/unpriced amounts contribute zero and are not submission-safe. Coverage means supported token/rate evidence, not a verified bill.

Custom base rates keep existing Zed hosted markup (×1.1) and OpenAI fast/priority policy (×2 when applicable), applied once from the selected row. A literal fast-model custom rule follows the existing literal-rate policy; service-tier evidence still applies. Local explanations report the effective multiplier and final estimate. Subscription charges, historical effective dates, tax, discounts and actual account bills are outside this feature.

## Request-wide pricing for a pass-through gateway

Use `"pricing_policy": "full_request_272k"` on a `provider_overrides` entry **only if the gateway bills the entire request at long rates above 272,000 prompt tokens**. Copy the exact `billingProviderId` and `rawModelId` from `tokscale pricing explain --json --no-spinner` into `provider_id` and `model_id`. A model prefix, provider hint, alias or matching catalog rates cannot enable this policy. Without it, custom threshold rates remain marginal per token bucket. Global `models` cannot opt in.

The [example](../examples/custom-pricing.json) uses `vendor` and `vendor/gpt-6.1-sol` as placeholders. Its rates in USD per million tokens are:

| Prompt tokens | Uncached input | Output | Cache read | Cache write |
| --- | ---: | ---: | ---: | ---: |
| ≤ 272,000 | 2 | 10 | 0.10 | 2.50 |
| > 272,000 | 4 | 15 | 0.20 | 5 |

Add uncached input, cache reads and cache writes once. Do not add cached tokens to an input total that already includes them. Output and reasoning use the selected output rate but do not count toward the threshold. For example, 270,540 uncached input + 7,936 cache reads = 278,476 prompt tokens. With 630 output tokens, the example estimates **$1.0931972** instead of **$0.5481736** at base rates. Exactly 272,000 and known multi-request aggregates use base rates. Provider-reported costs still win, including zero.

Supply all eight prices in `pricing`, using one unit per rate. The long cache write field is `cache_creation_input_token_cost_per_million_tokens_above_272k_tokens` or `cache_creation_input_token_cost_above_272k_tokens`. The calculator scales writes by the long-to-base input ratio. Base input must be positive and the quoted long write price must agree with that ratio. One write rate covers all durations in each tier; do not combine this card with separate hourly rates or other thresholds. `tokscale pricing validate-overrides --strict --json --no-spinner` checks the ratio as well as the fields. An invalid card is skipped as a whole, not used as a partial or marginal override.

For this override, `tokscale pricing explain --json --no-spinner` reports `pricingPolicy: "full_request_272k"` and `rateBasis: "base"` or `"above_272k_tokens"`. A reported cost has `rateBasis: "reported"` and no custom policy.

## Commands and local diagnostics

```sh
tokscale pricing claude-sonnet-4 --billing-provider vertex --source custom --json --no-spinner
tokscale pricing list-overrides --json --no-spinner
tokscale pricing validate-overrides --strict --json --no-spinner
tokscale pricing explain --json --no-spinner
```

`--provider` still selects a pricing source (`custom`, `litellm`, `openrouter`, `models.dev`); it is not a billing channel. `--source` is the clearer equivalent. A lookup without `--billing-provider` cannot choose scoped rules, even if only one exists. Forced upstream sources bypass custom. Custom-only queries, validation and listing are offline.

`pricing explain` is a local per-message report using cached catalogs and local overrides without network fetches. It reports attribution provider, billing identity/evidence, raw/display model, price source/scope, matched model, normalization/alias evidence, base-rate basis, effective multiplier, final estimate, coverage and estimate status. When a selected price is unsafe for submission, `submissionSafetyGap` identifies the evidence gap; `uncoveredBuckets` separately lists missing rates. Use `--billing-provider` to filter it. Incomplete normal report totals also produce a stderr warning; JSON stdout stays machine-readable. Private channel labels and explanation fields are not added to public submission payloads. Do not publish this local diagnostic report without reviewing it.

## Errors, history and downgrade behavior

Normal loading is best effort: invalid scoped entries are diagnosed and skipped. Every member of a duplicated normalized `(provider_id, model_id)` group is disabled, independent of array order. Global legacy duplicate keys retain last-valid-wins warnings. Valid rows remain usable, and skipped rows can fall back to global/upstream prices. `validate-overrides --strict` returns nonzero on any configuration error; ordinary warnings alone do not fail it. Diagnostics go to stderr and are also available in validation JSON. Configuration is a process snapshot, not hot-reloaded.

Cache wire migration preserves supported legacy messages, token splits, authoritative amounts (including zero), parent metadata and MiCode row provenance. Missing legacy billing identity stays Unknown. Existing sources are reparsed once to acquire explicit identity; cached Claude compacted history is retained and live duplicate metadata wins as one model/billing pair unless an authoritative amount requires the original authoritative pair. Equal-priority estimated copies with conflicting billing channels are conservatively Unknown. Within the current source roots, missing-source Claude cache entries survive only when they hold retained compacted history, including pre-provenance legacy entries whose retained subset cannot be identified. Ordinary deleted, uncompacted Claude sessions are pruned, as are missing-source cache entries for other clients, including legacy entries still awaiting billing-identity backfill. Failed or unstable identity backfills keep the original messages and coupled metadata and remain eligible for a later retry. Failed cache decoding/migration never replaces the original shard with an empty one. Pricing edits alone do not trigger source rescans.

Old configuration files need no rewrite. Older binaries may ignore `provider_overrides` or reject a `pricing_policy` they do not recognize, so downgrading can change estimates. Do not rely on scoped pricing with an older version.

## Source-format limits

For Codex and OMP response-scoped usage, Tokscale can use a uniquely matched local Magpie response ID and agreeing token counters to identify the served model. This search includes the current `usage.jsonl` and numbered plain or gzipped parts under Magpie’s sibling `usage-archive/` directory. A plain part takes precedence over its compressed copy while rotation is in progress. For T3-hosted Codex requests, the gateway’s native session must also match the rollout thread. Failed streams, remote or reported rows, duplicate IDs, router labels and conflicting OpenCodex claims cannot establish an identity. The gateway ledger does not add token usage, and its provider is not billing-channel evidence. OMP attribution additionally requires a recognized completed `stopReason`, `stop_reason`, `finishReason` or `finish_reason` on the client message or entry; rows without it cannot use the Magpie response ID. For ordinary Codex `token_count` rows, both reports must provide matching input and output counts. Cache and reasoning counts must agree when both reports include them, including explicit zeroes. Negative counts or conflicting cache aliases prevent response attribution. Turn and model IDs must also agree when present. The gateway must also identify the requested model. A confirmation by order alone cannot change attribution. The original rollout key still controls replay deduplication. Conflicting copies lose their gateway evidence. Only the response ID is kept in the local Codex cache, so changing the ledger takes effect on the next scan without rewriting the transcript.

Provider-shaped model strings are not automatically billing evidence. The Roo task-log parser uses `modelInfo.providerId` only: [Roo's protocol classifier](https://github.com/RooCodeInc/Roo-Code/blob/b867ec9145750d0ae1ff7f02d35406e9bf2a0b16/packages/types/src/provider-settings.ts#L530-L547) collapses several channels into an API protocol family. Mux's persisted `byModel` prefix remains Unknown because [gateway normalization](https://github.com/coder/xum/blob/9484694582925d4e1e3687cfacdb18c3ef99908f/src/common/utils/providers/modelEntries.test.ts#L174-L224) removes the actual routing label. Reasonix and FX model-prefix-only records likewise remain Unknown; this avoids guessing from vendor or plugin namespaces. All can still use legacy global rules and upstream estimates. An explicit channel field can be supported later when the source format supplies one.

Jcode snapshot-wide `provider_key` is mutable when the user changes routes, so it is attribution only for historical snapshot messages. A journal append batch's own provider metadata can establish billing for newly observed message IDs in that batch. Missing or unknown metadata never inherits the previous batch's billing channel. Later corrections keep the first-observed billing identity, including Unknown for snapshot history and records that originally had no usable token counts.
