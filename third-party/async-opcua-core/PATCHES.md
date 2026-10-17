## NG-Gateway Local Patches

This directory vendors `async-opcua-core 0.18.0` so NG-Gateway can ship a
protocol-level compatibility fix before it is available from crates.io.

### `SecurityMode=None` OpenSecureChannel nonce

OPC UA Part 6 states that when `SecurityMode=None`, OpenSecureChannel messages
are not signed or encrypted, nonces are ignored, and nonce fields should be set
to null. The upstream `SecureChannel::create_random_nonce()` generated a
32-byte nonce even when `SecurityPolicy=None`, which made strict clients such as
KepServerEX close the connection immediately after the OpenSecureChannel
response. Prosys OPC UA Browser tolerates the non-null nonce, which is why the
issue only reproduced with KepServerEX at the customer site.

The local patch keeps nonces empty whenever either the selected
`SecurityPolicy` or `MessageSecurityMode` is `None`. Secure endpoints such as
`Basic256Sha256 + SignAndEncrypt` still generate policy-sized nonces and keep
the original key-derivation behavior.

Validation:

- `cargo test -p async-opcua-core`
- `cargo test -p ng-plugin-opcua-server`

When upgrading `async-opcua`, remove this local patch only after confirming that
the upstream `OpenSecureChannelResponse.server_nonce` is null for
`SecurityMode=None` and policy-sized for secure modes.

### Security token renewal units and bounded arithmetic

`SecureChannel::token_renewal_deadline` formerly interpreted the millisecond
`RevisedLifetime` as seconds and extended it by one third. The deadline now uses
milliseconds and an exact integer 25% overlap; retained remote keys use the same
integer calculation. The 75% renewal threshold widens before multiplication to
avoid overflow at large UInt32 lifetimes. Fixed-clock tests cover a 2000 ms token,
expiry, and UInt32::MAX without depending on an idle TCP timeout.

Sources: [OPC UA Part 6 6.7.4](https://reference.opcfoundation.org/specs/OPC-10000-6/6.7.4)
and [Part 4 5.6.2.1](https://reference.opcfoundation.org/specs/OPC-10000-4/5.6.2.1),
public edition 1.05.07, reviewed 2026-09-20. This local change modifies the existing
MPL-2.0 upstream source; copyright and license headers are retained.

### Rust 1.95 all-feature verification

The optional `env_expansion` path uses a tail expression instead of a redundant
return. Its boolean tests assert boolean values directly and check the typed YAML
error for every noncanonical spelling, instead of aborting at the first spelling
with `should_panic`. Configuration behavior is unchanged; these adjustments keep
the managed patch set compatible with the workspace's strict all-feature lint gate.

## Finite UACP frame admission

`TcpCodec` requires a validated `FrameSizeLimit` from the actual receive buffer.
It validates the complete eight-byte header before waiting for any body: invalid
types, sizes below the header and frames exceeding that finite ceiling fail
immediately. Its chunk-decoding options use the wire-frame ceiling; complete
unencrypted Message body limits stay with the transport assembling chunks.
HEL/ACK can only narrow the initial codec bound. Direct/reverse client and server
paths, the metered gateway connector and all native fixtures are migrated.
The old one-argument constructor and unused unchecked allocating
`MessageHeader::read_bytes` path are removed without aliases or wrappers.

The native stream regression keeps the peer open after sending only the eight
bytes of an oversized header. It must report the error before EOF or body data.
Fragmented legal frames and coalesced frames remain covered independently. These
checks are not an aggregate queued-request, decoded-object or RSS budget.

## Server request receive ownership

The maintained server now owns incoming body/chunk limits separately from its
outbound response buffer. ACK advertises the server's request contract; HEL
limits constrain responses only. RequestReceiver authenticates and validates
association sequence numbers before Abort or message retention, counts Final
against the complete body/count limits and releases partial messages on failure.
The ordinary single-frame path has no extra chunk-vector allocation. Transport
Request is defined at its receive owner and internal consumers use that path
directly, without a forwarding export or old parser path.

## Request identifier ownership

SendBuffer no longer assigns RequestIds or retains an association counter. Its
callers supply the identifier owned by the native client's pending-response
state. Replacing an encoding buffer cannot reset correlation or displace an
in-flight callback. The old allocator method is deleted with all callers
migrated; UInt32 exhaustion is handled by association retirement at the pending
owner, independently of secure-message sequence numbers.
