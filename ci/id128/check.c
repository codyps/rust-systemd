#include <stdint.h>
#include <string.h>
#include <sd-id128.h>

// Match sd_journal_seek_monotonic_usec. On ARM the leading pointer makes
// the register used for the start of the ID depend on the argument ABI.
int check_id(const uint8_t *expected, sd_id128_t id, uint64_t usec) {
    return usec == UINT64_C(0x123456789abcdef0) &&
           memcmp(id.bytes, expected, sizeof(id.bytes)) == 0;
}
