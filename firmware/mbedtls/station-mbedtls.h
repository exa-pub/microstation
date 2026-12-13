/* Put in front of every C file of the MbedTLS build (.cargo/config.toml: TARGET_CFLAGS,
 * C_INCLUDE_PATH). mbedtls-rs-sys compiles the library for size (CMake's MinSizeRel, -Os) and
 * has no setting for it; this makes it -O2.
 *
 * Measured on a Core2 (console `cbench`, 16 kB records in PSRAM, as a session has them):
 * ChaCha20-Poly1305, the cipher of the call's host, opens a record in 4.9 ms instead of
 * 9.3-9.9 ms (3.3 MB/s instead of 1.7); TLS handshakes take 0.83 s instead of 1.17 s (ECDSA
 * hosts) and 0.58 s instead of 0.66 s (RSA). AES-GCM does not change (0.45-0.5 MB/s). Flash:
 * +18.2 kB of code. docs/decisions/tls-handshake.md has the summary.
 *
 * After changing this file or the two settings: `cargo clean --release -p mbedtls-rs-sys`
 * (cargo does not see that the library has to be built again). */
#pragma GCC optimize("O2")

/* ChaCha20, Poly1305 and their AEAD come from crates/chachapoly (Rust, the rounds in Xtensa
 * assembly; src/alt.rs has the C functions): one pass over a record instead of two, about
 * twice as fast. Their contexts: chacha20_alt.h, poly1305_alt.h, chachapoly_alt.h here (the
 * layouts of MbedTLS's own). MbedTLS's self-tests of the three modules stay in the library
 * and test these. */
#define MBEDTLS_CHACHA20_ALT
#define MBEDTLS_POLY1305_ALT
#define MBEDTLS_CHACHAPOLY_ALT
