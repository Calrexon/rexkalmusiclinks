/* Volume change inside a CELT-only Opus packet, without going through PCM.
 *
 * The packet's symbols are read with libopus's decoder functions up to the normalized band shapes
 * (no inverse MDCT, no post-filter), the band energies are shifted by the gain, and the packet is
 * written again with libopus's encoder functions (no MDCT, no signal analysis). The shapes are
 * quantized again by libopus's own search, against the bit allocation the new energies leave.
 *
 * This calls libopus internals, which are not a public interface: it is compiled against the
 * headers of one exact libopus version (opus-internal/, see build.rs) and refuses to start when
 * the linked library reports another version. The reading follows celt_decode_with_ec and the
 * writing celt_encode_with_ec; the tf and dynalloc loops are adapted from them, under libopus's
 * licence:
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
#include <math.h>
#include <stdlib.h>
#include <string.h>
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

#define NB 21   /* bands of a fullband frame */
#define N 960   /* samples of a 20 ms frame */
#define LM 3
#define C 2
#define SILENT (-28.f)

typedef struct {
  const CELTMode *mode;
  int arch;
  celt_glog src_e[2 * NB]; /* band energies of the source stream (its decoder's state) */
  celt_glog out_e[2 * NB]; /* band energies of the stream we write (the listener's state) */
  opus_uint32 rng;
  int force_intra; /* the next frame is coded without prediction from out_e */
  celt_norm shapes[C * N];
  opus_uint32 ranges[2]; /* the range coder's final state: as read, as written (0: none) */
  celt_norm *kept; /* measurement only: the shapes as read from the last frame */
} Gain;

void *rl_celt_gain_new(void) {
  int err;
  Gain *x;
  const CELTMode *mode;
  if (!strstr(opus_get_version_string(), RL_OPUS_VERSION)) return NULL;
  mode = opus_custom_mode_create(48000, N, &err);
  if (!mode || mode->nbEBands != NB) return NULL;
  x = calloc(1, sizeof *x);
  if (!x) return NULL;
  x->mode = mode;
  x->arch = opus_select_arch();
  return x;
}

void rl_celt_gain_free(void *p) {
  Gain *x = p;
  if (x) free(x->kept);
  free(x);
}

/* Measurement only: keep the normalized band shapes (2 x 960 values, left then right) of every
 * frame as they were read, before writing changes them. Returns them, or NULL. */
const float *rl_celt_gain_keep_shapes(void *p) {
  Gain *x = p;
  if (!x->kept) x->kept = calloc(C * N, sizeof *x->kept);
  return x->kept;
}

/* The source jumped (seek): its energies are unknown again. The listener's are not touched. */
void rl_celt_gain_reset_source(void *p) {
  Gain *x = p;
  memset(x->src_e, 0, sizeof x->src_e);
}

/* The listener's decoder has been given the source's own packets so far: it holds what the
 * source's decoder holds. (If our idea of that is off, as after a short warm-up, the error is
 * the same on both sides and cancels in what is written.) */
void rl_celt_gain_follow_source(void *p) {
  Gain *x = p;
  memcpy(x->out_e, x->src_e, sizeof x->out_e);
  x->force_intra = 0;
}

/* As `rl_celt_gain_follow_source`, for a listener whose decoder was last fed frames `offset`
 * (log2) away from the unchanged ones (the track before this one, at a volume): what it holds is
 * that far from what a listener of the unchanged streams holds. */
void rl_celt_gain_follow_source_at(void *p, float offset) {
  Gain *x = p;
  int i;
  if (!(offset > -40.f && offset < 40.f)) offset = 0;
  for (i = 0; i < C * NB; i++) {
    celt_glog e = x->src_e[i] + offset;
    x->out_e[i] = e < SILENT ? SILENT : e > 40.f ? 40.f : e;
  }
  x->force_intra = 0;
}

/* The listener was sent a silence frame that is not in the source (a pause): a decoder's
 * energies are at the floor after it, and a listener of the unchanged stream would be there too. */
void rl_celt_gain_silence(void *p) {
  Gain *x = p;
  int i;
  for (i = 0; i < C * NB; i++) x->src_e[i] = x->out_e[i] = SILENT;
}

/* The listener was sent a silence frame in place of the frame just written (muted): its decoder's
 * energies are at the floor; the source's go on. */
void rl_celt_gain_muted(void *p) {
  Gain *x = p;
  int i;
  for (i = 0; i < C * NB; i++) x->out_e[i] = SILENT;
}

/* What the listener's decoder holds is unknown (it was fed by another path). */
void rl_celt_gain_force_intra(void *p) { ((Gain *)p)->force_intra = 1; }

/* Checks only: the range coder's final state of the last frame, `which` 0 as read from the source
 * packet and 1 as written. A decoder given the same packet ends with the same value
 * (OPUS_GET_FINAL_RANGE); a difference means it read other symbols than these. */
unsigned rl_celt_gain_range(void *p, int which) { return ((Gain *)p)->ranges[which != 0]; }

/* One 20 ms fullband stereo CELT frame (the Opus packet without its TOC byte), `len` bytes in,
 * `len` bytes out. `shift`: log2 of the gain. Returns `len`; 0 for a silence frame (send the
 * source packet as it is); -1 when the frame cannot be handled (nothing usable in `out`). */
int rl_celt_gain_frame(void *p, const unsigned char *in, int len, unsigned char *out, float shift) {
  Gain *x = p;
  const CELTMode *mode = x->mode;
  const opus_int16 *eBands = mode->eBands;
  ec_dec dec;
  ec_enc enc;
  int i, c, tell, total_bits;
  int silence, pf_on = 0, octave = 0, pf_period_bits = 0, qg = 0, tapset = 0, has_tapset = 0;
  int transient, intra, spread = SPREAD_NORMAL, has_spread = 0, trim = 5, has_trim = 0;
  int anti_rsv, anti_on = 0;
  int tf_raw[NB], tf_res[NB], tf_select = 0;
  int cap[NB], offsets[NB], boosts[NB], fine_quant[NB], fine_priority[NB], pulses[NB];
  int intensity = 0, dual_stereo = 0, coded;
  opus_int32 bits, balance;
  celt_norm *X = x->shapes;
  unsigned char masks[C * NB];
  celt_ener bandE[C * NB];
  celt_glog target[C * NB], error[C * NB];
  opus_val32 delayed_intra = 0;

  x->ranges[0] = x->ranges[1] = 0;
  if (len > 1275) return -1;
  if (len < 2) {
    /* Nothing coded (a lost or DTX frame): a decoder conceals it, at the level it was playing.
     * What its energies are afterwards is not known here. */
    x->force_intra = 1;
    return 0;
  }

  /* ---- read (celt_decode_with_ec) ---- */
  ec_dec_init(&dec, (unsigned char *)in, len);
  total_bits = len * 8;
  tell = ec_tell(&dec);
  silence = tell >= total_bits ? 1 : tell == 1 ? ec_dec_bit_logp(&dec, 15) : 0;
  if (silence) {
    for (i = 0; i < C * NB; i++) x->src_e[i] = x->out_e[i] = SILENT;
    return 0;
  }
  if (tell + 16 <= total_bits) {
    pf_on = ec_dec_bit_logp(&dec, 1);
    if (pf_on) {
      octave = ec_dec_uint(&dec, 6);
      pf_period_bits = ec_dec_bits(&dec, 4 + octave);
      qg = ec_dec_bits(&dec, 3);
      if (ec_tell(&dec) + 2 <= total_bits) {
        tapset = ec_dec_icdf(&dec, tapset_icdf, 2);
        has_tapset = 1;
      }
    }
    tell = ec_tell(&dec);
  }
  transient = tell + 3 <= total_bits ? ec_dec_bit_logp(&dec, 3) : 0;
  tell = ec_tell(&dec);
  intra = tell + 3 <= total_bits ? ec_dec_bit_logp(&dec, 3) : 0;
  unquant_coarse_energy(mode, 0, NB, x->src_e, intra, &dec, C, LM);
  { /* tf_decode, keeping the raw flags */
    opus_uint32 budget = dec.storage * 8, t = ec_tell(&dec);
    int logp = transient ? 2 : 4, curr = 0, changed = 0;
    int rsv = t + logp + 1 <= budget;
    budget -= rsv;
    for (i = 0; i < NB; i++) {
      if (t + logp <= budget) {
        curr ^= ec_dec_bit_logp(&dec, logp);
        t = ec_tell(&dec);
        changed |= curr;
      }
      tf_raw[i] = curr;
      logp = transient ? 4 : 5;
    }
    if (rsv && tf_select_table[LM][4 * transient + 0 + changed] !=
                   tf_select_table[LM][4 * transient + 2 + changed])
      tf_select = ec_dec_bit_logp(&dec, 1);
  }
  tell = ec_tell(&dec);
  if (tell + 4 <= total_bits) {
    spread = ec_dec_icdf(&dec, spread_icdf, 5);
    has_spread = 1;
  }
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
    if (t + (6 << BITRES) <= tb) {
      trim = ec_dec_icdf(&dec, trim_icdf, 7);
      has_trim = 1;
    }
  }
  for (i = 0; i < NB; i++) tf_res[i] = tf_select_table[LM][4 * transient + 2 * tf_select + tf_raw[i]];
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
  if (ec_get_error(&dec) || ec_tell(&dec) > total_bits) return -1;
  x->ranges[0] = dec.rng;
  if (x->kept) memcpy(x->kept, X, sizeof x->shapes);
  { /* The writer's internal checks end the process: give it finite shapes only. */
    float sum = 0;
    for (i = 0; i < C * N; i++) sum += X[i] * X[i];
    if (!(sum < 1e6f)) return -1;
  }

  /* ---- write (celt_encode_with_ec); every symbol under the condition the reader has ---- */
  for (c = 0; c < C; c++)
    for (i = 0; i < NB; i++) {
      celt_glog e = x->src_e[c * NB + i];
      if (!(e > -40.f && e < 40.f)) return -1; /* also NaN */
      target[c * NB + i] = MAX32(SILENT, e + shift);
      bandE[c * NB + i] = (celt_ener)exp(0.6931471805599453 * (e + eMeans[i]));
    }
  ec_enc_init(&enc, out, len);
  ec_enc_bit_logp(&enc, 0, 15);
  if (ec_tell(&enc) + 16 <= total_bits) {
    ec_enc_bit_logp(&enc, pf_on, 1);
    if (pf_on) {
      ec_enc_uint(&enc, octave, 6);
      ec_enc_bits(&enc, pf_period_bits, 4 + octave);
      ec_enc_bits(&enc, qg, 3);
      if (ec_tell(&enc) + 2 <= total_bits) ec_enc_icdf(&enc, tapset, tapset_icdf, 2);
      else if (has_tapset) return -1;
    }
  } else if (pf_on) return -1;
  if (ec_tell(&enc) + 3 <= total_bits) ec_enc_bit_logp(&enc, transient, 3);
  else if (transient) return -1;
  quant_coarse_energy(mode, 0, NB, NB, target, x->out_e, total_bits, error, &enc, C, LM, len,
                      intra || x->force_intra, &delayed_intra, 0, 0, 0);
  { /* tf_encode from the raw flags */
    opus_uint32 budget = enc.storage * 8, t = ec_tell(&enc);
    int curr = 0, changed = 0, logp = transient ? 2 : 4, select = tf_select;
    int rsv = t + logp + 1 <= budget;
    budget -= rsv;
    for (i = 0; i < NB; i++) {
      if (t + logp <= budget) {
        ec_enc_bit_logp(&enc, tf_raw[i] ^ curr, logp);
        t = ec_tell(&enc);
        curr = tf_raw[i];
        changed |= curr;
      } else
        tf_raw[i] = curr;
      logp = transient ? 4 : 5;
    }
    if (rsv && tf_select_table[LM][4 * transient + 0 + changed] !=
                   tf_select_table[LM][4 * transient + 2 + changed])
      ec_enc_bit_logp(&enc, select, 1);
    else
      select = 0;
    for (i = 0; i < NB; i++) tf_res[i] = tf_select_table[LM][4 * transient + 2 * select + tf_raw[i]];
  }
  if (ec_tell(&enc) + 4 <= total_bits) ec_enc_icdf(&enc, spread, spread_icdf, 5);
  else if (has_spread) spread = SPREAD_NORMAL;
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
    if (t + (6 << BITRES) <= tb - total_boost) ec_enc_icdf(&enc, trim, trim_icdf, 7);
    else trim = 5;
  }
  (void)has_trim;
  bits = (((opus_int32)len * 8) << BITRES) - (opus_int32)ec_tell_frac(&enc) - 1;
  anti_rsv = transient && bits >= ((LM + 2) << BITRES) ? (1 << BITRES) : 0;
  bits -= anti_rsv;
  coded = clt_compute_allocation(mode, 0, NB, offsets, cap, trim, &intensity, &dual_stereo, bits,
                                 &balance, pulses, fine_quant, fine_priority, C, LM, &enc, 1, coded,
                                 coded - 1);
  quant_fine_energy(mode, 0, NB, x->out_e, error, NULL, fine_quant, &enc, C);
  quant_all_bands(1, mode, 0, NB, X, X + N, masks, bandE, pulses, transient ? 8 : 0, spread,
                  dual_stereo, intensity, tf_res, len * (8 << BITRES) - anti_rsv, balance, &enc, LM,
                  coded, &x->rng, 5, x->arch, 0);
  if (anti_rsv > 0) ec_enc_bits(&enc, anti_on, 1);
  quant_energy_finalise(mode, 0, NB, x->out_e, error, fine_quant, fine_priority,
                        len * 8 - ec_tell(&enc), &enc, C);
  ec_enc_done(&enc);
  if (ec_get_error(&enc)) {
    x->force_intra = 1; /* out_e no longer matches what was sent */
    return -1;
  }
  x->force_intra = 0;
  x->ranges[1] = enc.rng;
  return len;
}
