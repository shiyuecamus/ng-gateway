# Native XML owner migration

The starting package is the verified published `async-opcua-xml 0.19.0` archive, MPL-2.0. All original16 archive members and registry checksum are recorded in `m02-xml019-independent-review.json`; the historical package lock is excluded and the candidate resolves with Cargo.

The native stream owner uses quick-xml0.42 String events. It retains general references and CDATA as XML values, rejects incomplete current elements and undeclared/illegal references, and selects the document element after a prologue. Public reader/writer/error/schema paths name their real owners; root and encoding compatibility re-exports are removed, and actual019 codegen callers must migrate directly. Original reader tests and independently checked semantic regressions remain.

This is an in-progress native migration. Complete typed schema, namespace identity, ordered mixed content, escaping, actual resource/cancel/deadline ownership, producer/caller migration, current source gates, official regeneration, peer and platform acceptance remain explicit requirements. The isolated9-test scope does not close them.

The retained original source now belongs to one immutable flat XML element graph. Expanded names and ordered/mixed contents have explicit native owners; child views share that owner, the raw EO duplicate is removed, and serialization preserves original encoded order while making inherited namespace bindings explicit. Scalar conversion consumes Cow values without copying an already owned joined string. XMLSchema boolean1/0 and XML whitespace follow their lexical domain. Current15-test/strict review is not full resource or generator acceptance; all generator QName/type/field callers and original budget/cancel/deadline transfer remain required.


Runtime Types/Nodes now select this same implementation and use the concrete reader/writer/error
owners directly. The former `consume_as_text`, `consume_content` and `consume_raw` APIs are removed;
their actual implementations/callers migrate to `read_scalar_text`, `parse_scalar` and
`read_inner_xml`. Scalar text preserves value whitespace and rejects nested markup; only lexical
parsing trims XML's four whitespace characters. The independent DOM comparison keeps every input
and checks either the exact scalar value or explicit complex-content refusal. No old method or
root compatibility export remains. Runtime child adapters also reject an incomplete current
element and ExtensionObject Body lookup terminates on EOF. These semantic gates do not qualify
all allocation, empty/null/QName, tool/transport, lifecycle or platform requirements.
