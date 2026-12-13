/* MBEDTLS_CHACHA20_ALT (station-mbedtls.h): the context of crates/chachapoly (src/alt.rs), the
 * layout of MbedTLS's own (the Rust bindings, made without the switch, agree on its size). */
#ifndef STATION_CHACHA20_ALT_H
#define STATION_CHACHA20_ALT_H
#include <stddef.h>
#include <stdint.h>
typedef struct mbedtls_chacha20_context {
    uint32_t MBEDTLS_PRIVATE(state)[16];
    uint32_t MBEDTLS_PRIVATE(keystream)[16];     /* the last block's keystream, as words */
    size_t MBEDTLS_PRIVATE(keystream_bytes_used);
} mbedtls_chacha20_context;
#endif
