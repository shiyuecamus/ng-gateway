# Local Pulsar client patch

- Upstream: https://github.com/streamnative/pulsar-rs
- Upstream package revision: `2a043aeaa44f6c485db2075a47c98cb1c2b87f8d` (published crate VCS metadata).
- Registry package: `pulsar 6.6.0`, pinned exactly by the gateway plugin.
- License: upstream `MIT OR Apache-2.0`. `COPYRIGHT`, `LICENSE-MIT`, and `LICENSE-APACHE` are retained unchanged.
- Original `src/producer.rs` SHA-256: `3892e96b063ff139f215bb6feb9273d6740a5a0d3bdc065e1318374620c7177d`.

`ProducerBuilder::build_single_topic` constructs one exact-topic native producer through broker lookup and `TopicProducer::new`. It bypasses partition metadata enumeration and never falls back to `build`. This lets the gateway enforce physical producer count and topic identity byte quotas before each creation, including when broker partition metadata changes concurrently. The original partition-aware builder and wire protocol are unchanged.

The gateway owns bounded logical-topic routing, deterministic key-based physical partition selection, explicit producer close, and the native receipt/metadata-race tests in `ng-gateway-northward/pulsar`. This generic client patch is independent of the IEC 61850 implementation.

`ServiceDiscovery::lookup_partitioned_topic_number` also narrows the existing physical-partition fast path to an exact numeric `-partition-N` suffix on the local topic name. A marker in an ordinary topic, tenant, or namespace must not skip logical partition metadata lookup. The gateway's local protocol peer covers these cases, including overflowing numeric suffixes.

For non-batched producers, `TopicProducer::close` recovers a disconnected transport by looking up the original topic and registering the same producer name and id before issuing `CLOSE_PRODUCER`. Only the broker's `Success` response confirms closure. Naming conflicts, different returned identities and absent acknowledgements remain errors; the gateway's existing total close deadline still bounds the operation. Confirmed closure rejects new sends and suppresses a detached duplicate close from `Drop`. The protocol peer covers transport loss, identity retention and withheld close acknowledgements. Apache Pulsar's producer-name ownership check is implemented in [`AbstractTopic.internalAddProducer` / `tryOverwriteOldProducer`](https://github.com/apache/pulsar/blob/v4.0.6/pulsar-broker/src/main/java/org/apache/pulsar/broker/service/AbstractTopic.java).

Connection establishment classifies an interrupted TCP/Pulsar handshake and transient socket failures as retryable within the existing connection retry budget. `Connection::new` preserves the original typed error after exhausting candidate addresses, including permanent authentication and protocol errors. The gateway peer simulates repeated handshake EOFs during close recovery and verifies that authentication rejection is reported without being retried or hidden as a generic I/O error.
