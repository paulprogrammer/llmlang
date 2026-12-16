// CRC32C (Castagnoli), the integrity checksum GCS reports. Software table
// implementation: an integrity check, not a security primitive, so it sits
// outside the FIPS boundary.
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

static uint32_t g_table[8][256];
static pthread_once_t g_once = PTHREAD_ONCE_INIT;

static void init_table(void) {
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++) c = (c & 1) ? (c >> 1) ^ 0x82F63B78u : c >> 1;
        g_table[0][i] = c;
    }
    for (uint32_t i = 0; i < 256; i++) {
        for (int t = 1; t < 8; t++) g_table[t][i] = (g_table[t - 1][i] >> 8) ^ g_table[0][g_table[t - 1][i] & 0xff];
    }
}

uint32_t llm_crc32c(uint32_t crc, const void* data, size_t len) {
    pthread_once(&g_once, init_table);
    const unsigned char* p = data;
    crc = ~crc;
    while (len >= 8) { // slicing-by-8
        uint32_t lo = crc ^ ((uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24);
        crc = g_table[7][lo & 0xff] ^ g_table[6][(lo >> 8) & 0xff] ^ g_table[5][(lo >> 16) & 0xff] ^ g_table[4][lo >> 24] ^
              g_table[3][p[4]] ^ g_table[2][p[5]] ^ g_table[1][p[6]] ^ g_table[0][p[7]];
        p += 8;
        len -= 8;
    }
    while (len--) crc = (crc >> 8) ^ g_table[0][(crc ^ *p++) & 0xff];
    return ~crc;
}

void llm_crc32c_b64(uint32_t crc, char out[9]) {
    static const char tbl[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    unsigned char b[4] = {(unsigned char)(crc >> 24), (unsigned char)(crc >> 16), (unsigned char)(crc >> 8), (unsigned char)crc};
    out[0] = tbl[b[0] >> 2];
    out[1] = tbl[((b[0] & 3) << 4) | (b[1] >> 4)];
    out[2] = tbl[((b[1] & 15) << 2) | (b[2] >> 6)];
    out[3] = tbl[b[2] & 63];
    out[4] = tbl[b[3] >> 2];
    out[5] = tbl[(b[3] & 3) << 4];
    out[6] = '=';
    out[7] = '=';
    out[8] = 0;
}
