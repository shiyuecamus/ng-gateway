# Async OPC-UA Crypto

Part of [async-opcua](https://crates.io/crates/async-opcua), a general purpose OPC-UA library in rust.

Cryptographic operations use the maintained AWS-LC provider. Vetted RustCrypto DER codecs supply certificate structure encoding and borrowed parsing.

Currently supported security policies:

 - `Basic256` (Deprecated)
 - `Basic128Rsa15` (Deprecated)
 - `Basic256Sha256`
 - `Aes256Sha256RsaPss`
 - `Aes128Sha256Oaep`

There's also some general tooling for working with and generating X509 Certificates, as well as support for the _legacy_ password encryption/decryption scheme in OPC-UA.

You are unlikely to want to use this library directly, but it is used in both the server and client parts `async-opcua`.

## Gateway certificate validation profile

An exact certificate pin establishes trust, and never bypasses certificate signature,
issuer-chain, application usage, validity, hostname or ApplicationUri checks. The validated
application profile rejects certificate-verification/time-check overrides before I/O;
it does not select a fabricated verification time. Existing controlled reference callers
must supply valid material and enable verification. Automatic trust, where explicitly
configured by a native caller, persists material only after validation succeeds.

The application PKI directory has three public-material roles:

- `trusted/`: trusted certificates with the existing SHA-1 thumbprint filename identity.
- `issuers/`: issuer certificates used to build a chain; presence here does not grant trust.
- `crl/`: complete signed RFC 5280 v2 CRLs, including AKI and CRLNumber. CA-issued paths
  require current revocation information for the leaf and intermediates. Self-signed
  application pins still require a valid self-signature and application usage.

Each role accepts at most 64 regular files, with 128 KiB encoded and 64 KiB DER per file.
Symlinks, trailing material, malformed roles, non-current/invalid CRLs and incomplete paths
are refused. Material vectors and decode buffers use the original store allocation domain;
verification has nonblocking fixed CPU admission. User-certificate validation shares issuer
cryptography while user authorization remains with the independent authenticator allowlist.
User certificates use the Part 6 user profile: a common name, AKI and non-CA basic
constraints; any declared key usage must permit digital signatures. Application SAN,
encryption usages and mandatory application EKU are not imposed on a user identity.
Signature, complete issuer path, validity, selected-policy key length and revocation
checks still apply before the proof of possession or user allowlist can authorize it.

X509 owns one original-domain admitted immutable DER allocation. Clones share that same
allocation and its credit through the last observer. PEM/DER/wire constructors require the
real caller DecodeScope; synchronous consumers borrow as_der(). The former no-scope
constructors and raw to_der()/as_byte_string() serialization APIs are removed. Certificate
reads require bounded regular files, exact reads and EOF checks.
CertificateStore::read_cert now returns the original typed Error, including quota refusal;
callers must propagate it before any outer configuration-display boundary. Borrowed DER views replace
owned certificate/name/SAN decoding trees. At most 64 extensions are inspected per certificate.

CertificatePins preserves the existing driver limits (16 pins / 1 MiB) and server limits
(64 pins / 4 MiB). Configuration validation normalizes valid PEM/base64 pins to canonical
base64 DER by reusing each input String allocation in place. Runtime materialization uses
its actual preparation domain for every certificate, filename and collection backing.
Application certificates use the required application usages without keyCertSign on a
non-CA identity; existing invalid identities require explicit operator replacement.

Generation now borrows RDN, issuer, SPKI, SAN and extension fields instead of constructing
or cloning an owned certificate AST. Every encoded field, TBS, signature scratch and final
DER target uses the key's original domain; final output admission precedes native signing.
The obsolete x509-cert builder/hazmat feature requests are removed. Owning generation
factories return the original typed Error, including admission failure, instead of a generic
issuance string. Callers are migrated without compatibility entry points.

These changes do not establish complete accounting for caller-owned X509Data input,
retained metadata/capability/error consumers, native I/O internals or provider
opaque workspaces. Those original duties require exact input/target-bound qualification
before Gateway release. No broad PKI or whole-program completion follows from these changes.

The explicit independent path/usage/revocation regression takes a private, separately
verified corpus path from test-only `NG_OPCUA_PKI_REFERENCE_CASES` and runs with `--ignored`.
It is separate from ordinary unit tests and actual Gateway PKI interoperability.
