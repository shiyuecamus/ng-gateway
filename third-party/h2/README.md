# H2

A Tokio aware, HTTP/2 client & server implementation for Rust.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://opensource.org/licenses/MIT)
[![Crates.io](https://img.shields.io/crates/v/h2.svg)](https://crates.io/crates/h2)
[![Documentation](https://docs.rs/h2/badge.svg)][dox]

More information about this crate can be found in the [crate documentation][dox].

[dox]: https://docs.rs/h2

## Features

* Client and server HTTP/2 implementation.
* Implements the full HTTP/2 specification.
* Passes [h2spec](https://github.com/summerwind/h2spec).
* Focus on performance and correctness.
* Built on [Tokio](https://tokio.rs).

## Non goals

This crate is intended to only be an implementation of the HTTP/2
specification. It does not handle:

* Managing TCP connections
* HTTP 1.0 upgrade
* TLS
* Any feature not described by the HTTP/2 specification.

This crate is now used by [hyper](https://github.com/hyperium/hyper), which will provide all of these features.

## Usage

To use `h2`, first add this to your `Cargo.toml`:

```toml
[dependencies]
h2 = "0.3"
```

Next, add this to your crate:

```rust
extern crate h2;

use h2::server::Connection;

fn main() {
    // ...
}
```

## FAQ

**How does h2 compare to [solicit] or [rust-http2]?**

The h2 library has implemented more of the details of the HTTP/2 specification
than any other Rust library. It also passes the [h2spec] set of tests. The h2
library is rapidly approaching "production ready" quality.

Besides the above, Solicit is built on blocking I/O and does not appear to be
actively maintained.

**Is this an embedded Java SQL database engine?**

[No](https://www.h2database.com).

[solicit]: https://github.com/mlalic/solicit
[rust-http2]: https://github.com/stepancheg/rust-http2
[h2spec]: https://github.com/summerwind/h2spec


## Gateway native data and output ownership

The ordinary client/server APIs remain available. A registered runtime source
is captured once for codec receiving data, decoded HPACK values, retained table
data and bounded stream/event capacity. Ordinary standalone connections remain
unregistered; a foreign registered source is rejected. Existing wire, frame,
header-list, flow-control, stream-ID, reset and close rules remain enforced.
Private index/container metadata is bounded by the public protocol limits and
is not claimed as byte-exact application data accounting under resource profile B.

Response extensions carry the existing `ng_gateway_runtime::admission::output::Output`
value. Its publication authority survives headers, DATA, trailers, priority
splitting and reclaim. Every native write and flush checks the original authority
and deadline. A fence failure after a partial frame terminates the connection;
discarding its tail would corrupt framing or HPACK state. Receiving data and
frozen aliases retain their data credit until the final backing retires, while
queued work retains actual cancellation, drain and close obligations.

### Unstable codec migration

With the existing `unstable` feature, `Codec::new` and
`Codec::with_max_recv_frame_size` now return `io::Result<Codec<...>>`; propagate
the construction error. The old infallible `From<T> for Codec<T, Bytes>` is
removed. Use `Codec::new(io)?`. Frame/HPACK receiving adapters use the exported
`ReceiveBuffer` so managed mutable growth cannot bypass original data admission.
All existing internal callers and original protocol fixtures use this path.
No compatibility forwarding constructors are provided.

Public allocator errors and owned fallible construction are propagated; no
universal private OOM recovery or private control-layout accounting is promised.
Dynamic-code residency and final native data/work ownership remain mandatory.
