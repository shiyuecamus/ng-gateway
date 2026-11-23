# Description

Configuration routines for [rustls](https://github.com/rustls/rustls) used by Step Function's commercial [DNP3](https://github.com/stepfunc/dnp3)
and [Modbus](https://github.com/stepfunc/rodbus) libraries.

The Gateway TLS build uses the shared `ng-gateway-pki` PEM reader and Rust 1.99.1.
Certificate files accept up to 1 MiB of PEM, 64 KiB of DER per certificate, and 64
certificates per trust or chain file. Pinned peer and local self-signed certificate
files require exactly one certificate. A separate key file accepts up to 128 KiB of
PEM and 64 KiB of DER. Supply a password for one encrypted PKCS#8 key. Without a
password, the file must contain one unencrypted PKCS#1, PKCS#8, or SEC1 key.

Encrypted import accepts PBES2. PBKDF2 may use at most 1,000,000 PRF calls across
all derived-key blocks. Scrypt may use at most 128 MiB plus 2 KiB of algorithm
workspace, 4,194,304 Salsa20/8 calls and 128 MiB of initial salted PRF input.
These bounds admit the locked scrypt implementation's recommended profile.
The password may be up to 128 KiB. Each linked library instance admits one
synchronous encrypted import at a time. An overlapping call receives a busy
error before decryption starts.

The repository and its standalone TLS workspaces select the local PBES2
package for both the parser and the cipher. Its derived-key destination and
the scrypt B, V and T work vectors are erased at the end of each operation.
