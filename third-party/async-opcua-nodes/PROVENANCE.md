# Maintained native node dependency

Upstream freeopcua/async-opcua async-opcua-nodes0.19.0 at commit
9ad28fc011002398f2e8a95696a50408a14531d9; original MPL-2.0 notices remain.

The maintained node builder migrates method arguments to the typed
ExtensionObject array owner. It does not restore the removed fallible tuple
From conversion or add compatibility exports. Native value semantics and
allocation remain owned by the native libraries, without gateway SDK imports.

E4 constructors receive a complete admitted Base and reference limit. Concrete
node values convert through TryFrom to NodeType, validating their class before
NodeAllocation retains the actual Box payload. The old builder factory and
NodeType::build paths are removed and every caller migrates directly.
NodeSetItems::new retains the original domain and iterator-owned payloads;
private iterator-box layout fees and the parallel build factory are removed.

Reference/type indexes reserve logical typed data slots in their original domain.
Private hash bucket/control layouts and internal rehash peaks are unmeasured.
A refused correlated reference insertion returns its unconsumed slot reservations
and preserves both directions; each identifier/value retains its own payload owner.
Reservations have one authoritative ByteLease rather than a second mirrored count.
These codec and resident-state contracts do not replace actual Gateway, business,
performance, platform or recovery qualification.
