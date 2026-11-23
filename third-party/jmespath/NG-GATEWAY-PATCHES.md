# Native JSON literal ownership patch

- Upstream: https://github.com/jmespath/jmespath.rs
- Published source: jmespath 0.5.0, registry SHA-256 094f2a852a5b9d2fa1a37e9295b3e65ce181b3abf1b16445467b101ca1c4c6e2.
- The complete official source and MIT license are retained. Published lockfiles and package VCS metadata are excluded from product inputs.

The native lexer calls `Variable::from_json` for backtick literals. Its generic `deserialize_any` visitor treated serde_json arbitrary-precision floating-point numbers as ordinary objects. The gateway's complete workspace activates that feature through the native OPC UA producer, so valid numeric literals changed meaning.

`Variable::from_json` now validates the complete original JSON through serde_json's public `RawValue` interface and decodes each native JSON kind through typed serde_json operations. Native arrays and objects recurse over their actual values; numbers retain the public `Number` representation, and ordinary private-looking object keys are never used as numeric type tags. Serde remains responsible for all JSON grammar, escapes, numeric validity and complete-input rejection. No JSON serialize/parse roundtrip, alternate expression language, private-marker coercion or compatibility API is introduced.

All original upstream unit/compliance/doc tests are retained. Stable `sync`/non-sync and arbitrary-precision behavior require explicit qualification; the upstream `specialized` feature remains nightly-only and is not a product feature. Native allocation/work/opaque ownership and final gateway business/platform qualification remain separate obligations in the upgrade ledger.

The native generic Serde serializer now distinguishes its normal struct state from the exact serde_json 1.0.154 Number SerializeStruct representation. This is a pinned and tested Serde adapter; ordinary SerializeMap keys and raw literal objects never trigger numeric interpretation. It avoids constructing an intermediate JSON tree or text for generic searches. Missing/duplicate/malformed numeric fields and invalid map sequencing produce typed errors. The literal reader carries the original serde_json 128 container allowance through every child, rejecting container128 before recursion; private RawValue capture must not restart that allowance. Generic search, ordinary-map and depth-boundary regressions are retained with all upstream suites.

Stable Rust compiles the original generic trait implementation without parsing nightly specialization syntax. The original specialized implementations remain in a cfg-loaded private module for the existing nightly-only feature; no API alias or lint suppression is added. Floating comparison uses primitive associated constants rather than a shadowing deprecated std::f64 module.
