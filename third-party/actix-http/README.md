# `actix-http`

> HTTP types and services for the Actix ecosystem.

<!-- prettier-ignore-start -->

[![crates.io](https://img.shields.io/crates/v/actix-http?label=latest)](https://crates.io/crates/actix-http)
[![Documentation](https://docs.rs/actix-http/badge.svg?version=3.19.0)](https://docs.rs/actix-http/3.19.0)
![Version](https://img.shields.io/badge/rustc-1.88+-ab6000.svg)
![MIT or Apache 2.0 licensed](https://img.shields.io/crates/l/actix-http.svg)
<br />
[![dependency status](https://deps.rs/crate/actix-http/3.19.0/status.svg)](https://deps.rs/crate/actix-http/3.19.0)
[![Download](https://img.shields.io/crates/d/actix-http.svg)](https://crates.io/crates/actix-http)
[![Chat on Discord](https://img.shields.io/discord/771444961383153695?label=chat&logo=discord)](https://discord.gg/NWpN5mmg3x)

<!-- prettier-ignore-end -->

## Examples

```rust
use std::{env, io};

use actix_http::{HttpService, Response};
use actix_server::Server;
use futures_util::future;
use http::header::HeaderValue;
use tracing::info;

#[actix_rt::main]
async fn main() -> io::Result<()> {
    env::set_var("RUST_LOG", "hello_world=info");
    env_logger::init();

    Server::build()
        .bind("hello-world", "127.0.0.1:8080", || {
            HttpService::build()
                .client_timeout(1000)
                .client_disconnect(1000)
                .finish(|_req| {
                    info!("{:?}", _req);
                    let mut res = Response::Ok();
                    res.header("x-head", HeaderValue::from_static("dummy value!"));
                    future::ok::<_, ()>(res.body("Hello world!"))
                })
                .tcp()
        })?
        .run()
        .await
}
```

## Sponsors

<a href="https://www.blacksmith.sh/">
  <img src="https://raw.githubusercontent.com/actix/actix-web/main/.github/sponsors/blacksmith.png" alt="CI powered by Blacksmith" width="280" />
</a>

## Gateway native output contract

This maintained source starts from crates.io actix-http 3.19.0, archive SHA256
`b796ba3c974e5133f6ca1a2c4e97c5941ea1a46d202df83344afaa18219f1a62`.
`ResponseHead::output_owner` carries the original publication and allocation domain
through middleware body transformations. The HTTP/1 dispatcher admits encoded
backing before allocation, checks authority before actual writes, retains the
response through the underlying flush, and retires I/O/backing/credit before its
owner on teardown. A returned response head clears ownership before pooling.
Callers attach ownership to the whole response before Logger/Compress/CORS or
boxing; no MessageBody compatibility hook is retained.

The owner trait is defined once in `ng_gateway_runtime::admission::output`.
HTTP/2 transfers the same owner through its response extension into the maintained
h2 send queue. There is no body-module compatibility re-export.

The publication watch is an admitted owned future: callers migrate from the old
borrowed `revoked().await` to `Arc::clone(&publication).revoked()?`, then poll or
await that future. Allocation refusal is handled before waiting. HTTP/1 and
HTTP/2 register their sending task with this original watch before real writes
and flushes, so cancellation and the original deadline wake stalled I/O.

Native HTTP/2 codec copies are admitted in the original domain and retain their
owner through the actual underlying flush. These source changes require separate
current-source qualification; HPACK/compressor opaque workspace, native blocking
and server-stop joins and final gateway acceptance remain separate gates.

`OutputOwner::allocation_budget` borrows the original byte domain directly.
Native backing and retained HPACK cache storage use concrete `ByteLease` values;
boxed receipt forwarding APIs have been removed. Cache bytes survive a completed
publication without retaining its operation permit. These changes retain their
separate current-source qualification and remaining infrastructure gates.

Managed compression output now admits the initial writer backing and every
old/new growth pair in the original byte domain. Each returned Bytes alias
retains its actual backing receipt and publication. Native constructor errors
are explicit terminal body errors; Zstd errors no longer select identity, and
the decoder constructor propagates errors instead of panicking. These changes
require current source-bound output tests. Opaque compressor workspace, private
Bytes/Arc control-block physical retirement, scheduler memory and real native
worker/server-stop joins remain separate open resource gates.

Native `OutputOwner` implementations are bound with `Output::new`; transport
fields and response extensions carry this admitted `Output` value. Raw
`Arc<dyn OutputOwner>`/Weak handles no longer escape. The final private strong
handle retires its shared block before dropping the concrete delegate Box and
returning their combined original layout credit. The same private retirement
primitive is used by canonical cancellation state. This scoped change does not
close private Bytes owner metadata, opaque workspace or native worker joins.

## Maintained header data ownership

The normal upstream HTTP APIs and Actix's own `HeaderMap` remain available,
including constructors, `From` conversions and `Clone`. The native HTTP patch
retains owned lowercase name backing, consistent value equality/hashing,
alias-safe mutable iterators and the upstream checked-capacity reservation fix.
Private map metadata is outside the effective B byte-exact resource contract.

H1 normalized custom names and H2 decoded names/values retain their original
admitted data backing through the final native alias. H2 response preparation
preserves repeated values, removes hop-by-hop fields and completes before
publication authority transfers. A preparation error drops the body before its
authority and resets with `INTERNAL_ERROR`, which does not invite request replay.

Response payload and extensions retire before their head's authority. Pooled
heads clear prior request fields before releasing authority; borrowed response
builders retain the original authority. These data and residency guarantees do
not promise recovery from every private allocator OOM.
