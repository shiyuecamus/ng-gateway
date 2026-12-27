# async-opcua-client provenance

- Package: `async-opcua-client`, exactly `0.19.0`.
- Pinned upstream repository archive SHA-256: `cd308a3f57f13515f493126f0a9d46b633781e6cf774e1489c3f366f4a815536` (the complete repository archive, not a registry-package digest).
- Upstream commit: [`9ad28fc011002398f2e8a95696a50408a14531d9`](https://github.com/FreeOpcUa/async-opcua/tree/9ad28fc011002398f2e8a95696a50408a14531d9/async-opcua-client).
- Upstream subtree: `async-opcua-client`; original `.cargo_vcs_info.json` is retained.
- License: MPL-2.0, as declared by the package and source SPDX notice. `LICENSE.md` is copied from that upstream commit's repository root. See `NOTICE` for redistribution requirements.
- Import baseline: the official 0.19 package sources and pinned repository schemas, semantically rebased with the retained business/data/work-lifecycle changes. This workspace owns dependency resolution.
- Historical initial 0.18 deadline patch SHA-256 (not the current merged source): `58bd2b9dcdd74f680efe0eb77279120deac04e1a690eb3884551fc3250fa34af`.

Existing test descriptions below state retained contracts and test definitions. They do not assert a fresh Session, certificate, principal or security-mode test run; held qualifications remain unexecuted and product acceptance remains open.

The maintained changes enforce one absolute request deadline across secure-channel renewal, queue admission, response waiting, chunk encoding, and native writes. Expired or abandoned queued requests never acquire transport sequence numbers. Interruption after entering the native send buffer closes the association by dropping both IO halves, so remaining command bytes cannot be flushed later.

The southward OPC UA driver depends directly on this exact client version for `Write::deadline`. The workspace patch routes all compatible client consumers to this implementation. The existing relative-timeout API continues to serve ordinary client services; it computes one deadline at its entry and does not renew that budget between stages.

Tests include native chunk-buffer boundary regressions. Reference-server tests and adapter tests belong to the same maintained boundary; they must not be presented as independent-vendor interoperability or OPC UA conformance certification.

The workspace import also moves the sample-configuration test output to its
existing temporary-file helper instead of requiring a sibling samples checkout.
Added TCP reference-server tests exercise None, Basic256Sha256/Sign, and
Basic256Sha256/SignAndEncrypt with explicit certificate mutual trust and hostname
verification, queued deadline expiry, caller cancellation, and secure-channel
renewal. Token identity changes on the same channel are checked directly;
server-side Write counters prove abandoned requests did not reach the service.
The queue fault is an explicit pause of the real native transport poll owner,
not an assumption that a slow server handler blocks the client's outbound queue.
The mid-chunk transport tests use deterministic bounded in-memory streams and
are separate evidence from these real TCP/security tests.

R0.1 also gives the `Read` builder an explicit absolute deadline and routes it
through the existing `send_until` owner. Gateway collection passes its original
deadline through this builder; queue and security-renewal time cannot renew it.
Read result cardinality is validated by the gateway before mapping point values.

A4 routes CreateSubscription and CreateMonitoredItems through the same absolute
deadline owner. Session methods consume their concrete service builders and
reject builders from another session; the old positional APIs and internal
forwarding constructor are removed, with all callers and the Rustdoc example
migrated. Callback state is installed before item requests so legal early Publish
notifications remain observable. Create response handles and cardinality are
validated before completing local registration. Real TCP None, Sign and
SignAndEncrypt regressions exercise queue expiry and temporary-item cleanup.
These tests share this stack's reference server and are distinct from the
independent FreeOpcUa 1.1.5 gateway integration evidence.

Read also rejects a ResponseHeader.requestHandle that differs from the exact
request before returning any values. The independent peer preserves the native
transport RequestId while changing only the response-header handle; the original
gateway incorrectly activated that namespace response. Gateway tests qualify
the corrected rejection separately from deadline and subscription faults.

A4 receive ownership validates the full unencrypted response body and all
chunks, including Final, before retaining each fragment or decoding values.
TransportState consumes the actual TransportConfiguration; its unused receive
buffer argument and mirrored ChunkInfo owners are removed. Verified chunks stay
in arrival order without sorting or rebuilding a second vector, preserving
legitimate sequence-number wrap. Abandoned service replies release partial
ownership after security and sequence validation and before payload decoding.
OpenSecureChannel replies retain their separate native key-maintenance duty.

The original request owns common response-header correlation and permission to
update native keys. All services validate their exact requestHandle in the
transport before callbacks or key updates; the three per-builder duplicate
checks are removed. These receive bounds are per message and do not claim an
aggregate queued-request, decoded-heap, or process-RSS budget.

Client stream connectors now receive the validated native frame ceiling from
TransportConfiguration before direct, reverse or metered reads. The codec is
restricted to the negotiated server send size after ACK. Generic Message body
and wire-frame limits remain separate; an incomplete oversized fixed header
must terminate the framed reader while its peer is still open.

The native Publish scheduler now has a configured nonzero session window.
Integer nanosecond demand replaces the millisecond/f32 calculation, retaining
sub-millisecond precision and clipping concurrency before arithmetic overflow.
All trigger, tick and response replenishment paths use the same current window;
shrinking demand drains existing work and never cancels retained protocol owners.
Suppressed external triggers are consumed, and a full window waits for a response.
After BadTooManyPublishRequests, a successful outstanding response releases
backoff. If there is no outstanding request to satisfy Part 4's wait requirement,
the existing FatalFailure path closes the association instead of probing it.
This is a Publish-future count limit, not aggregate transport/decoded-heap bytes.

Pending native requests now hold independent ordinary-service, Publish and
channel-maintenance admission. Count credits move through queue payloads, native
send buffers, in-flight state and unaccepted replies; dropping a caller future
does not return a queued request's credit. Ordinary work is admitted before
waiting behind token renewal. Maintenance reserves one renewal and one close
slot independently of saturated service/Publish work. The old million-entry
queue and raw sender alias are removed, with native callers and fixtures migrated.
A send guard outlives retired transport buffers, and completion follows actual
buffer progress even when select chooses a simultaneously ready read branch.
These are per-association pending-count bounds, not aggregate encoded/decoded
heap or host-byte admission.

The canonical public Write owner is services::write::{Write, PreparedWrite}.
The old services::Write export and private attributes definition are removed;
all callers use the definition module. Write::prepare binds one admitted request
to the exact association and original deadline without enqueueing the control.
Only consuming PreparedWrite::send submits it, and the original payload vector
is moved rather than cloned. The driver prepares before the SDK dispatch grant,
revalidates session/namespace/binding afterward, and reports NotSent when the
prepared owner is abandoned by denied, expired, cancelled or reindexed permission.
Ambiguous failures after native submission remain indeterminate without retries.
RequestSend is defined in the public transport::admission module, with no
compatibility sender alias or forwarding re-export. Driver service capacity is
validated before persistence and exceeds the declared Read concurrency to
leave headroom for a collection window and a Session KeepAlive. Other ordinary
services share that lane; Publish and maintenance retain their independent lanes. Native and driver qualification must bind this exact source.

The pending-response owner allocates each association RequestId exactly once.
Encoding buffers no longer own counters or allocate identifiers. Checked UInt32
exhaustion retires the association before reuse; defensive entry admission never
displaces an existing callback. The AdmittedRequest handoff owns payload and
admission through native encoding with one absolute deadline. The former
SendBuffer allocator and wait-for-outgoing borrowed-buffer argument are removed.

E4 keeps the real request, decoded payload, cancellation/join and original association
owners. Browser hash indexes now reserve their logical typed data slots; their
private bucket/control allocation and internal rehash peaks are not measured.
Shared identity payloads retain their original owner and last-observer lifetime;
private Arc wrapper fees and universal library-internal OOM recovery requirements
are retired, not qualified as passing. Native URI, certificate/nonce error,
ACK protocol/buffer, event-handle, keepalive and Publish behavior follows the
reviewed 0.19 integration with the retained business boundaries.

Numeric identifier callers use the checked generated PascalCase variant names.
The exact original SymbolName remains metadata and numeric/wire IDs are unchanged.
All project callers migrate directly; no compatibility aliases or forwarding
exports are provided. Native codec/projection evidence remains distinct from
actual Session/security, full Gateway, performance, platform and recovery gates.

## Commissioning and controlled Method calls

The upstream coordinate stays at 0.19.0. The crates.io package SHA-256 is
`df6b6057fb54758328c3f069c39d55920470247e2cf183bbf9ab8a293d6604b4`.
The package contains 35 Rust members. The independent foundation baseline
`4a60f5659dea89761e947d323e8a271a7924fef1` contains 64 Rust members, including
the previous local adaptations. The [review inventory](../../ng-gateway-xtask/verification/architecture/vendor-provenance.json)
keeps both baseline digests, the original Git blobs, the normalized SHA-256
of the eight replaced Rust files before and after review, the separate new
`src/services/method.rs` and the revised manifest with `zeroize = 1.9.1`.
Line endings are normalized for Rust review. The registry archive is checked as raw bytes.

The [upstream Method implementation](https://github.com/FreeOpcUa/async-opcua/blob/9ad28fc011002398f2e8a95696a50408a14531d9/async-opcua-client/src/session/services/method.rs)
and [OPC UA Part 4, Call](https://reference.opcfoundation.org/specs/OPC-10000-4/5.12.2.2)
provide the service and response semantics. Preparation now admits the encoded
request against one absolute deadline and session. It cannot enqueue a Call.
Sending consumes that prepared owner. The original session is checked during
synchronous enqueue. Waiting on transport releases the publication lock.
The caller distinguishes a pre-queue refusal, a correlated service rejection,
and an unknown effect after handoff. Every response must have the original
request handle and the expected number of item results. Session helpers use
this same implementation. The former Call builder and its exports are removed.

The browser can pin the same session for all continuations and cleanup.
Identity debug output is redacted. Each owned password string is zeroized on
drop. This guarantee is scoped to that allocation. The independent peer tests
also exercise session replacement, response mismatch and exact wide outputs.
These observations do not imply a hardware or protocol certification.
