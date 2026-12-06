# ADR-0011: Fidelity over convenience in data interpretation

- **Status:** Accepted
- **Date:** 2026-12-06
- **Deciders:** GeoN core
- **Supersedes:** none

## Context

While bringing the Phase 1 prototype up, four separate "convenience" behaviours
surfaced that would each have produced plausible-looking but wrong results:

1. **`crs: null` vs omitted `crs`.** The GeoParquet spec gives these different
   meanings: omitted means "OGC:CRS84 by default", `null` means "the producer
   does not know". A serde model of `Option<Value>` collapses both to `None`, so
   loading a file with an explicitly unknown CRS and rewriting it would stamp
   EPSG:4326 onto the data.
2. **GeoJSON property order.** `serde_json`'s default `Map` is a `BTreeMap`, so
   property columns come out alphabetically rather than in document order.
3. **SRID integer width.** SQL integer literals are `Int64`; narrowing to `i32`
   with `as` truncates `4294967297` to `1`, silently attaching data to the wrong
   coordinate system.
4. **Unknown geometry types.** GeoParquet 1.1's native `point` encoding is a
   struct of doubles. Treating those bytes as WKB would "work" and produce
   nonsense coordinates.

## Decision

When a fast path and a faithful path disagree, GeoN takes the faithful path and
**states the less convenient behaviour in its documentation and its errors.**

Concretely:

- `GeoColumn::crs` keeps three distinct states (absent / explicit null / value)
  through a custom deserializer, and an explicit null always serializes back out.
- GeoJSON column order is alphabetical, documented in the module docs and in
  `QUERY_LANGUAGE.md`; enabling `preserve_order` (which pulls in `indexmap`) was
  rejected for Phase 1 and is recorded as a future option.
- Integers are narrowed with `i32::try_from`, and an out-of-range SRID is an
  error naming the value.
- Unsupported geometry encodings raise `GeoNError::NotImplemented` with the
  encoding name; nothing is guessed.

## Consequences

- Some queries are rejected that another engine would silently answer wrongly.
  This is the intended trade: a wrong spatial answer is more expensive than an
  error message.
- Column order from GeoJSON input may surprise users coming from document-order
  tools. It is deterministic, which makes diffs and tests stable.
- Writing tools must emit `crs` even when unknown, which makes GeoN output
  slightly more verbose than a minimal writer's.
- `GeoNError::NotImplemented` carries `&'static str`, so these messages cannot
  embed dynamic detail (such as the offending encoding name) without allocating.
  Accepted for Phase 1; revisit if the messages need file positions.

## Alternatives considered

| Alternative | Why rejected |
|---|---|
| Collapse null and absent CRS to "WGS84" | Silent wrong answers; the exact failure mode GeoN exists to avoid |
| Return an error for GeoJSON rather than sorting properties | Rejection would make a well-formed file unreadable for a cosmetic reason |
| Enable serde_json `preserve_order` | Adds `indexmap` to the dependency graph, which the lockfile does not carry; deferred, documented |
| Saturating integer casts | Still silently wrong, just differently wrong |
