/* Today's path with libopus's public API: decode, scale, encode. For perf. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <opus.h>
int main(int argc, char **argv) {
  FILE *f = fopen(argv[1], "rb"); int loops = argc > 2 ? atoi(argv[2]) : 3;
  fseek(f, 0, SEEK_END); long size = ftell(f); fseek(f, 0, SEEK_SET);
  unsigned char *buf = malloc(size); if (fread(buf, 1, size, f) != (size_t)size) return 1;
  int err; OpusDecoder *dec = opus_decoder_create(48000, 2, &err);
  OpusEncoder *enc = opus_encoder_create(48000, 2, OPUS_APPLICATION_AUDIO, &err);
  opus_encoder_ctl(enc, OPUS_SET_BITRATE(160000));
  opus_encoder_ctl(enc, OPUS_SET_SIGNAL(OPUS_SIGNAL_MUSIC));
  opus_encoder_ctl(enc, OPUS_SET_COMPLEXITY(6));
  static float pcm[5760 * 2]; unsigned char out[4000]; long frames = 0, bytes = 0;
  for (int l = 0; l < loops; l++)
    for (long p = 0; p + 2 <= size;) {
      int len = buf[p] | buf[p + 1] << 8; p += 2;
      int n = opus_decode_float(dec, buf + p, len, pcm, 5760, 0); p += len;
      if (n != 960) continue;
      for (int i = 0; i < n * 2; i++) pcm[i] *= 0.3f;
      bytes += opus_encode_float(enc, pcm, 960, out, sizeof out); frames++;
    }
  printf("%ld frames, %ld bytes out\n", frames, bytes);
  return 0;
}
