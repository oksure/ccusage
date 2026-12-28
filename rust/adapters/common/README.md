# ccusage-adapter-common

Share adapter file discovery, parsing infrastructure, and reports here. Choose
`EntrySource` for a loader producing standard entries and `UsageSource` for a
source with its own report pipeline. Keep typed read errors up to the shared
diagnostics boundary and keep raw log values out of warnings.

## Read concurrency

The [read plan](src/parallel/readers.rs) issues `ReadWorkers` for parallel
file discovery, chunked reads, the Claude walker and OpenCode message
scans. Serial reads skip the sizing callback. Streaming discovery starts
readers as files arrive, up to the planned worker count. Even one reader
can overlap discovery. A fixed batch needs at least two workers.

For plain `.json` and `.jsonl` files, take the larger of one reader per
16 files and one per 512 KiB, rounding up within the available slots.
A small batch runs on the calling thread. If any length is unknown, or
the batch includes other formats such as compressed logs or databases
with a write-ahead log, keep the full reader budget. Use `Split::ByCount`
for indirect reads such as Droid settings that lead to larger sidecars.

When a batch contains only `.json` documents with known sizes, the
reader plan also divides 32 MiB by the mean file size and rounds up.
This can reduce the number of readers to eight. Smaller plans keep
their original width. This is a scheduling estimate. Uneven file
sizes, decoded values and concurrent sources can increase peak memory.
A batch that also contains line-oriented logs keeps the file budget
above.

Amp, Cline, Codebuff, Gemini and legacy OpenCode message files reuse
JSON input storage within a single chunk or serial scan. Each reader
clears its buffer after each document, including skipped documents and
failed reads, and releases allocations over 4 MiB.
The buffer belongs to the scan and expires with it. Gemini JSONL
files still use the line reader.

Each thread started through a plan consumes a separate `ReadSlot`.
Neither the plan nor its slots can be copied. Verus checks the initial
worker count, the file and document budgets, the cap for grouped files
and that issuing a slot consumes exactly one available worker. Tests check
which thread runs callbacks. The policy applies within a source.
Independent sources and the native statusline have their own scheduling.

## Opening log files

The JSON, JSONL and reverse readers check the opened handle before
reading. On Unix the open is non-blocking so a FIFO substituted after
discovery cannot stall a worker. A link to a regular source is still
valid. The same metadata supplies the read stamp or the initial length.

An adapter selects a fixed decoder or opts into `MigratingJsonl`.
Only Codex uses the latter. If opening a discovered rollout returns
`NotFound`, the reader can open its `.jsonl` or `.jsonl.zst` sibling.
Verus checks the [decoder choices](src/jsonl/encoding.rs) and when
an alternate is allowed. Fixtures cover suffix recognition, the path
actually opened and corrupt input.

## Directory traversal

The shared walker stores unfinished directories on a stack, so the depth of
the directory tree does not determine the depth of the Rust call stack.
Verus checks [the work queue](src/walk/queue.rs) used at each step. A pending
directory runs before any deferred link. Links are taken in discovery order.
Taking one item preserves the other items. The queue returns no work exactly
when both collections are empty. Fixtures test early termination by the
visitor, filesystem identity resolution, duplicate suppression and directory
entry order.

## Parent chains

[Parent traversal](src/lineage.rs) resolves each reachable node once per
call. An adapter supplies the parent relation, how to inherit a result
and how to resolve a cycle. Only the repeated suffix is a cycle. Its
descendants inherit the shared result. Recompute after changing the
relation or the set of records that count towards a result.

## SQLite readers

The shared reader opens an existing database read-only and enables
`query_only` so that statements cannot populate temporary tables either.
SQLite accepts unknown pragmas silently. Each connection must report that
the setting took effect before the adapter can prepare its queries.

Verus checks the [setup sequence and token conversion](src/sqlite/session.rs).
The setup proof assumes each successful SQLite operation fulfills its contract.
Tests against the bundled SQLite library exercise the settings and attempted
writes. SQLite still manages its own locks, WAL sidecars and temporary storage.
Adapters use trusted queries and must leave the setting enabled.

When changing SQLite compile flags, rebuild `sqlite3-src` without cached
native objects. A library built with `SQLITE_OMIT_FLAG_PRAGMAS` cannot
confirm the setting and the reader will reject it.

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
