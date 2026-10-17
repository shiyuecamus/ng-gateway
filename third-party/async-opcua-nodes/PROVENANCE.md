# Maintained native node dependency

Upstream freeopcua/async-opcua async-opcua-nodes0.18.0 at commit
5b854e3e2ff225038367d57807de3b36b5dd7c6c; original MPL-2.0 notices remain.

The maintained node builder migrates method arguments to the typed
ExtensionObject array owner. It does not restore the removed fallible tuple
From conversion or add compatibility exports. Native value semantics and
allocation remain owned by the native libraries, without gateway SDK imports.
