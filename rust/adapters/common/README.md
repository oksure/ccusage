# ccusage-adapter-common

Share adapter file discovery, parsing infrastructure, and reports here. Choose
`EntrySource` for a loader producing standard entries and `UsageSource` for a
source with its own report pipeline. Keep typed read errors up to the shared
diagnostics boundary and keep raw log values out of warnings.

## Build layer

Built in the `foundation` Crane layer. A change here recompiles every adapter.

### Provider grouping for the local billing command

The fork's billing wrapper requests `CCUSAGE_BILLING_GROUPS=v1` only while
generating a unified daily JSON report. DSH and Pi group model rows by the
JSON tuple [provider, original display model, pricing evidence] after native
deduplication. Codex separates requests carrying an explicit paid plan from
those with no such evidence, before pricing each bucket with the same rates.
Missing or conflicting evidence is not a reason to infer a subscription.
These keys are internal to the wrapper. Ordinary reports keep their model IDs.
A route or a zero value does not establish the paid amount.

The GPT-6.3 Astra fallback uses Standard short and whole-request long rates
from https://developers.openai.com/api/docs/pricing?context-length=long
(2026-12-19), including cached input when checking the 272,000 boundary.

Hermes and OpenCode keep the logged provider in the grouping key. The
billing resolver does not infer a payment route from a model-only fallback.
Both adapters require matching provider, model and time evidence plus a
recorded zero to clear a missing-price warning for a historical free model.
Positive stored costs and explicitly configured prices take precedence.
