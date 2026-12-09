/* Experiment: change the volume of a CELT-only Opus packet without going through PCM.
 *
 * The packet's symbols are read with libopus's own decoder functions up to the normalized band
 * shapes (no inverse MDCT, no post-filter), the band energies are shifted by the gain, and the
 * packet is written again with libopus's encoder functions (no MDCT, no analysis). The shapes
 * are quantized again by libopus's PVQ search, so the timing here is pessimistic: a real
 * implementation would copy the pulses wherever the allocation did not change.
 *
 * For measurement only. It calls libopus internals, and the tf and dynalloc loops are adapted
 * from libopus's celt_decoder.c and celt_encoder.c, under libopus's licence:
 *
 * Copyright 2001-2023 Xiph.Org, Skype Limited, Octasic, Jean-Marc Valin, Timothy B. Terriberry,
 *                     CSIRO, Gregory Maxwell, Mark Borgerding, Erik de Castro Lopo, Mozilla, Amazon
 *
 * Redistribution and use in source and binary forms, with or without modification, are permitted
 * provided that the following conditions are met:
 *
 * - Redistributions of source code must retain the above copyright notice, this list of
 *   conditions and the following disclaimer.
 * - Redistributions in binary form must reproduce the above copyright notice, this list of
 *   conditions and the following disclaimer in the documentation and/or other materials provided
 *   with the distribution.
 * - Neither the name of Internet Society, IETF or IETF Trust, nor the names of specific
 *   contributors, may be used to endorse or promote products derived from this software without
 *   specific prior written permission.
 *
 * THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS ``AS IS'' AND ANY EXPRESS OR
 * IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND
 * FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR
 * CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
 * DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
 * DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY,
 * WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY
 * WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
 */
#ifdef HAVE_CONFIG_H
#include "config.h"
#endif
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include "opus.h"
#include "opus_custom.h"
#include "celt.h"
#include "modes.h"
#include "entenc.h"
#include "entdec.h"
#include "quant_bands.h"
#include "rate.h"
#include "bands.h"
#include "cpu_support.h"

#define NB 21
#define N 960
#define LM 3
#define C 2

typedef struct {
  const CELTMode *mode;
  int arch;
  celt_glog src_e[2 * NB]; /* energies of the source stream (decoder state) */
  celt_glog out_e[2 * NB]; /* energies of the stream we write (encoder state) */
  opus_uint32 rng;
  int last_coded;
  long frames, same_alloc, changed_bands;
} Xcode;

static void xcode_init(Xcode *x) {
  int err;
  memset(x, 0, sizeof *x);
  x->mode = opus_custom_mode_create(48000, N, &err);
  x->arch = opus_select_arch();
}

/* One CELT frame (the Opus packet without its TOC byte). Returns the output length, or -1 when
 * the frame is of a kind this experiment does not handle. `shift` is log2 of the gain. */
static int xcode_frame(Xcode *x, const unsigned char *in, int len, unsigned char *out, int out_len,
                       float shift) {
  const CELTMode *mode = x->mode;
  const opus_int16 *eBands = mode->eBands;
  ec_dec dec;
  ec_enc enc;
  int i, c, tell, total_bits;
  int silence, pf_on = 0, octave = 0, pf_period_bits = 0, qg = 0, tapset = 0;
  int transient, intra, spread = SPREAD_NORMAL, trim, anti_rsv, anti_on = 0;
  int tf_raw[NB], tf_res[NB], tf_select = 0, tf_changed = 0;
  int cap[NB], offsets[NB], boosts[NB], fine_quant[NB], fine_priority[NB], pulses[NB];
  int pulses_out[NB], fine_quant_out[NB], fine_priority_out[NB];
  int intensity = 0, dual_stereo = 0, coded;
  opus_int32 bits, balance;
  static celt_norm X[C * N];
  unsigned char masks[C * NB];
  celt_ener bandE[C * NB];
  celt_glog target[C * NB], error[C * NB];
  opus_val32 delayed_intra = 0;

  /* ---- read (celt_decode_with_ec) ---- */
  ec_dec_init(&dec, (unsigned char *)in, len);
  total_bits = len * 8;
  tell = ec_tell(&dec);
  silence = tell >= total_bits ? 1 : tell == 1 ? ec_dec_bit_logp(&dec, 15) : 0;
  if (silence) return -1;
  if (tell + 16 <= total_bits) {
    pf_on = ec_dec_bit_logp(&dec, 1);
    if (pf_on) {
      octave = ec_dec_uint(&dec, 6);
      pf_period_bits = ec_dec_bits(&dec, 4 + octave);
      qg = ec_dec_bits(&dec, 3);
      if (ec_tell(&dec) + 2 <= total_bits) tapset = ec_dec_icdf(&dec, tapset_icdf, 2);
    }
    tell = ec_tell(&dec);
  }
  transient = tell + 3 <= total_bits ? ec_dec_bit_logp(&dec, 3) : 0;
  tell = ec_tell(&dec);
  intra = tell + 3 <= total_bits ? ec_dec_bit_logp(&dec, 3) : 0;
  unquant_coarse_energy(mode, 0, NB, x->src_e, intra, &dec, C, LM);
  { /* tf_decode, keeping the raw flags */
    opus_uint32 budget = dec.storage * 8, t = ec_tell(&dec);
    int logp = transient ? 2 : 4, curr = 0;
    int rsv = t + logp + 1 <= budget;
    budget -= rsv;
    for (i = 0; i < NB; i++) {
      if (t + logp <= budget) {
        curr ^= ec_dec_bit_logp(&dec, logp);
        t = ec_tell(&dec);
        tf_changed |= curr;
      }
      tf_raw[i] = curr;
      logp = transient ? 4 : 5;
    }
    if (rsv && tf_select_table[LM][4 * transient + 0 + tf_changed] !=
                   tf_select_table[LM][4 * transient + 2 + tf_changed])
      tf_select = ec_dec_bit_logp(&dec, 1);
    for (i = 0; i < NB; i++) tf_res[i] = tf_select_table[LM][4 * transient + 2 * tf_select + tf_raw[i]];
  }
  tell = ec_tell(&dec);
  if (tell + 4 <= total_bits) spread = ec_dec_icdf(&dec, spread_icdf, 5);
  init_caps(mode, cap, LM, C);
  {
    int logp = 6;
    opus_int32 tb = total_bits << BITRES, t = ec_tell_frac(&dec);
    for (i = 0; i < NB; i++) {
      int width = C * (eBands[i + 1] - eBands[i]) << LM;
      int quanta = IMIN(width << BITRES, IMAX(6 << BITRES, width));
      int loop = logp, boost = 0, n = 0;
      while (t + (loop << BITRES) < tb && boost < cap[i]) {
        int flag = ec_dec_bit_logp(&dec, loop);
        t = ec_tell_frac(&dec);
        if (!flag) break;
        boost += quanta;
        tb -= quanta;
        loop = 1;
        n++;
      }
      offsets[i] = boost;
      boosts[i] = n;
      if (boost > 0) logp = IMAX(2, logp - 1);
    }
    trim = t + (6 << BITRES) <= tb ? ec_dec_icdf(&dec, trim_icdf, 7) : 5;
  }
  bits = (((opus_int32)len * 8) << BITRES) - (opus_int32)ec_tell_frac(&dec) - 1;
  anti_rsv = transient && bits >= ((LM + 2) << BITRES) ? (1 << BITRES) : 0;
  bits -= anti_rsv;
  coded = clt_compute_allocation(mode, 0, NB, offsets, cap, trim, &intensity, &dual_stereo, bits,
                                 &balance, pulses, fine_quant, fine_priority, C, LM, &dec, 0, 0, 0);
  unquant_fine_energy(mode, 0, NB, x->src_e, NULL, fine_quant, &dec, C);
  quant_all_bands(0, mode, 0, NB, X, X + N, masks, NULL, pulses, transient ? 8 : 0, spread,
                  dual_stereo, intensity, tf_res, len * (8 << BITRES) - anti_rsv, balance, &dec, LM,
                  coded, &x->rng, 0, x->arch, 0);
  if (anti_rsv > 0) anti_on = ec_dec_bits(&dec, 1);
  unquant_energy_finalise(mode, 0, NB, x->src_e, fine_quant, fine_priority, len * 8 - ec_tell(&dec),
                          &dec, C);
  if (ec_get_error(&dec)) return -1;

  /* ---- write (celt_encode_with_ec) ---- */
  for (c = 0; c < C; c++)
    for (i = 0; i < NB; i++) {
      target[c * NB + i] = x->src_e[c * NB + i] + shift;
      bandE[c * NB + i] = (celt_ener)exp(0.6931471805599453 * (x->src_e[c * NB + i] + eMeans[i]));
    }
  ec_enc_init(&enc, out, out_len);
  total_bits = out_len * 8;
  ec_enc_bit_logp(&enc, 0, 15);
  ec_enc_bit_logp(&enc, pf_on, 1);
  if (pf_on) {
    ec_enc_uint(&enc, octave, 6);
    ec_enc_bits(&enc, pf_period_bits, 4 + octave);
    ec_enc_bits(&enc, qg, 3);
    ec_enc_icdf(&enc, tapset, tapset_icdf, 2);
  }
  ec_enc_bit_logp(&enc, transient, 3);
  quant_coarse_energy(mode, 0, NB, NB, target, x->out_e, total_bits, error, &enc, C, LM, out_len,
                      intra, &delayed_intra, 0, 0, 0);
  { /* tf_encode from the raw flags */
    int curr = 0, logp = transient ? 2 : 4;
    for (i = 0; i < NB; i++) {
      ec_enc_bit_logp(&enc, tf_raw[i] ^ curr, logp);
      curr = tf_raw[i];
      logp = transient ? 4 : 5;
    }
    if (tf_select_table[LM][4 * transient + 0 + tf_changed] !=
        tf_select_table[LM][4 * transient + 2 + tf_changed])
      ec_enc_bit_logp(&enc, tf_select, 1);
  }
  ec_enc_icdf(&enc, spread, spread_icdf, 5);
  {
    int logp = 6;
    opus_int32 tb = total_bits << BITRES, total_boost = 0, t = ec_tell_frac(&enc);
    for (i = 0; i < NB; i++) {
      int width = C * (eBands[i + 1] - eBands[i]) << LM;
      int quanta = IMIN(width << BITRES, IMAX(6 << BITRES, width));
      int loop = logp, boost = 0, j;
      for (j = 0; t + (loop << BITRES) < tb - total_boost && boost < cap[i]; j++) {
        int flag = j < boosts[i];
        ec_enc_bit_logp(&enc, flag, loop);
        t = ec_tell_frac(&enc);
        if (!flag) break;
        boost += quanta;
        total_boost += quanta;
        loop = 1;
      }
      if (j) logp = IMAX(2, logp - 1);
      offsets[i] = boost;
    }
  }
  ec_enc_icdf(&enc, trim, trim_icdf, 7);
  bits = (((opus_int32)out_len * 8) << BITRES) - (opus_int32)ec_tell_frac(&enc) - 1;
  anti_rsv = transient && bits >= ((LM + 2) << BITRES) ? (1 << BITRES) : 0;
  bits -= anti_rsv;
  {
    int coded_out = clt_compute_allocation(mode, 0, NB, offsets, cap, trim, &intensity, &dual_stereo,
                                           bits, &balance, pulses_out, fine_quant_out,
                                           fine_priority_out, C, LM, &enc, 1, coded, coded - 1);
    int diff = coded_out != coded;
    for (i = 0; i < NB; i++)
      if (pulses_out[i] != pulses[i] || fine_quant_out[i] != fine_quant[i]) diff++;
    x->frames++;
    if (!diff) x->same_alloc++;
    x->changed_bands += diff;
    coded = coded_out;
  }
  quant_fine_energy(mode, 0, NB, x->out_e, error, NULL, fine_quant_out, &enc, C);
  quant_all_bands(1, mode, 0, NB, X, X + N, masks, bandE, pulses_out, transient ? 8 : 0, spread,
                  dual_stereo, intensity, tf_res, out_len * (8 << BITRES) - anti_rsv, balance, &enc,
                  LM, coded, &x->rng, 5, x->arch, 0);
  if (anti_rsv > 0) ec_enc_bits(&enc, anti_on, 1);
  quant_energy_finalise(mode, 0, NB, x->out_e, error, fine_quant_out, fine_priority_out,
                        out_len * 8 - ec_tell(&enc), &enc, C);
  ec_enc_done(&enc);
  if (ec_get_error(&enc)) return -2;
  return out_len;
}

static double now(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec + t.tv_nsec * 1e-9;
}

static double snr(const float *ref, const float *x, long n) {
  double s = 0, e = 0;
  for (long i = 0; i < n; i++) {
    s += (double)ref[i] * ref[i];
    e += ((double)ref[i] - x[i]) * ((double)ref[i] - x[i]);
  }
  return 10 * log10(s / (e + 1e-30));
}

int main(int argc, char **argv) {
  if (argc < 3) return fprintf(stderr, "usage: xcode <packets> <gain> [out.raw]\n"), 2;
  float gain = atof(argv[2]);
  FILE *f = fopen(argv[1], "rb");
  fseek(f, 0, SEEK_END);
  long size = ftell(f);
  fseek(f, 0, SEEK_SET);
  unsigned char *buf = malloc(size);
  if (fread(buf, 1, size, f) != (size_t)size) return 1;
  long count = 0;
  for (long p = 0; p + 2 <= size; p += 2 + (buf[p] | buf[p + 1] << 8)) count++;

  int err, lookahead;
  OpusDecoder *dec_a = opus_decoder_create(48000, 2, &err);
  OpusDecoder *dec_b = opus_decoder_create(48000, 2, &err);
  OpusDecoder *dec_c = opus_decoder_create(48000, 2, &err);
  OpusEncoder *enc = opus_encoder_create(48000, 2, OPUS_APPLICATION_AUDIO, &err);
  opus_encoder_ctl(enc, OPUS_SET_BITRATE(160000));
  opus_encoder_ctl(enc, OPUS_SET_SIGNAL(OPUS_SIGNAL_MUSIC));
  opus_encoder_ctl(enc, OPUS_SET_COMPLEXITY(6));
  opus_encoder_ctl(enc, OPUS_GET_LOOKAHEAD(&lookahead));

  float *ref = calloc(count * N * 2, sizeof(float));  /* gain x decode(original) */
  float *ours = calloc(count * N * 2, sizeof(float)); /* decode(transcoded) */
  float *base = calloc((count + 1) * N * 2, sizeof(float)); /* decode(encode(gain x decode)) */
  Xcode x;
  xcode_init(&x);
  unsigned char out[2000], out_c[4000];
  long k = 0, skipped = 0, identical = 0, bytes_in = 0, bytes_out = 0, bytes_base = 0;
  double t_x = 0, t_base = 0;
  float shift = (float)(log(gain) / log(2.0));
  static float pcm[5760 * 2];
  for (long p = 0; p + 2 <= size;) {
    int len = buf[p] | buf[p + 1] << 8;
    const unsigned char *pkt = buf + p + 2;
    p += 2 + len;
    if (opus_decode_float(dec_a, pkt, len, pcm, 5760, 0) != N) continue;
    for (int i = 0; i < N * 2; i++) ref[k * N * 2 + i] = gain * pcm[i];

    /* Today's path, timed: decode, scale, encode. */
    {
      static OpusDecoder *dec_t;
      static float tmp[5760 * 2];
      if (!dec_t) dec_t = opus_decoder_create(48000, 2, &err);
      double t0 = now();
      opus_decode_float(dec_t, pkt, len, tmp, 5760, 0);
      for (int i = 0; i < N * 2; i++) tmp[i] *= gain;
      int n = opus_encode_float(enc, tmp, N, out_c, sizeof out_c);
      t_base += now() - t0;
      bytes_base += n;
      opus_decode_float(dec_c, out_c, n, base + k * N * 2, N, 0);
    }

    int n = -1;
    if ((pkt[0] >> 3) == 31 && (pkt[0] & 7) == 4 && len > 2 && len <= (int)sizeof out) {
      double t0 = now();
      n = xcode_frame(&x, pkt + 1, len - 1, out + 1, len - 1, shift);
      t_x += now() - t0;
    }
    if (n < 0) {
      skipped++;
      memcpy(out, pkt, len);
      n = len - 1;
    } else {
      out[0] = pkt[0];
      if (!memcmp(out, pkt, len)) identical++;
    }
    bytes_in += len;
    bytes_out += n + 1;
    if (opus_decode_float(dec_b, out, n + 1, ours + k * N * 2, N, 0) != N) fprintf(stderr, "bad packet %ld\n", k);
    k++;
  }
  double seconds = k * 0.02;
  long skip = 50 * N * 2; /* leave the first second out: decoders converge */
  long n = (k - 51) * N * 2;
  printf("%ld frames (%.0f s), gain %.3f (%.2f dB), %ld not handled\n", k, seconds, gain,
         20 * log10(gain), skipped);
  printf("packet-domain: %.3f ms per s, SNR %.2f dB, %ld identical packets, %.1f kbps (source %.1f)\n",
         t_x * 1000 / seconds, snr(ref + skip, ours + skip, n), identical,
         bytes_out * 8 / seconds / 1000, bytes_in * 8 / seconds / 1000);
  printf("  same allocation in %.1f%% of frames, %.2f changed bands per frame\n",
         100.0 * x.same_alloc / (x.frames ? x.frames : 1), (double)x.changed_bands / (x.frames ? x.frames : 1));
  printf("decode+encode: %.3f ms per s, SNR %.2f dB, %.1f kbps\n", t_base * 1000 / seconds,
         snr(ref + skip, base + skip + lookahead * 2, n), bytes_base * 8 / seconds / 1000);
  if (argc > 3) {
    FILE *o = fopen(argv[3], "wb");
    fwrite(ours, sizeof(float), k * N * 2, o);
    fclose(o);
  }
  return 0;
}
