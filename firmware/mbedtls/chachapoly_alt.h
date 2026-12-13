/* MBEDTLS_CHACHAPOLY_ALT (station-mbedtls.h): the context of crates/chachapoly (src/alt.rs),
 * the layout of MbedTLS's own. */
#ifndef STATION_CHACHAPOLY_ALT_H
#define STATION_CHACHAPOLY_ALT_H
#include <stdint.h>
#include "mbedtls/chacha20.h"
#include "mbedtls/poly1305.h"
typedef struct mbedtls_chachapoly_context {
    mbedtls_chacha20_context MBEDTLS_PRIVATE(chacha20_ctx);
    mbedtls_poly1305_context MBEDTLS_PRIVATE(poly1305_ctx);
    uint64_t MBEDTLS_PRIVATE(aad_len);
    uint64_t MBEDTLS_PRIVATE(ciphertext_len);
    int MBEDTLS_PRIVATE(state);
    mbedtls_chachapoly_mode_t MBEDTLS_PRIVATE(mode);
} mbedtls_chachapoly_context;
#endif
