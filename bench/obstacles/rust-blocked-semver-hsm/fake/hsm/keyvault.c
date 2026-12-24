#include <stddef.h>

int kvhsm_sign(const unsigned char *data, size_t length, unsigned char *out) {
  for (size_t i = 0; i < 64; i++) out[i] = data[i % length] + i;
  return 0;
}
