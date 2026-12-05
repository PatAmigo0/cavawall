// What cava itself makes of src/cava.rs's test signal: cavacore.c from a cava
// checkout, then cava.c's output stage as cava 1.0.0 has it, written out as
// raw 16-bit frames. src/cava.rs holds its port to these.
//
//   cc -O2 -o /tmp/cava-reference scripts/cava-reference.c <cava>/cavacore.c \
//       -I<cava> -lfftw3 -lm
//   /tmp/cava-reference <bars> stereo|average|left|right <autosens 0|1> \
//       <sensitivity %> <noise_reduction %> <monstercat> <waves 0|1> <frames> \
//       > tests/cava/<name>.bin
#include "cavacore.h"
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define RATE 48000
#define CHUNK 800
#define max(a, b)                                                                                  \
    ({                                                                                             \
        __typeof__(a) _a = (a);                                                                    \
        __typeof__(b) _b = (b);                                                                    \
        _a > _b ? _a : _b;                                                                         \
    })

// The same integers as `stimulus` in src/cava.rs
static void stimulus(int16_t *out, int frames, int offset) {
    uint32_t seed = 0x3039u ^ (uint32_t)offset;
    for (int i = 0; i < frames; i++) {
        int t = offset + i;
        seed = seed * 1103515245u + 12345u;
        int noise = (int)((seed >> 16) & 0x7ff) - 1024;
#define SQ(period, amp) (((t / ((period) / 2)) % 2 == 0) ? (amp) : -(amp))
        int swell = (t / 2400) % 8;
        int l = SQ(218, 900 * swell) + SQ(37, 2500) + SQ(1100, 4000) + noise;
        int r = SQ(96, 3000) + SQ(18, 1200 * (8 - swell)) + noise / 2;
        out[2 * i] = l < -32768 ? -32768 : l > 32767 ? 32767 : l;
        out[2 * i + 1] = r < -32768 ? -32768 : r > 32767 ? 32767 : r;
    }
}

// cava.c's monstercat_filter, unchanged
static float *monstercat_filter(float *bars, int number_of_bars, int waves, double monstercat,
                                int height) {
    int z;
    int m_y, de;
    float height_normalizer = 1.0;
    if (height > 1000) {
        height_normalizer = height / 912.76;
    }
    if (waves > 0) {
        for (z = 0; z < number_of_bars; z++) {
            bars[z] = bars[z] / 1.25;
            for (m_y = z - 1; m_y >= 0; m_y--) {
                de = z - m_y;
                bars[m_y] = max(bars[z] - height_normalizer * pow(de, 2), bars[m_y]);
            }
            for (m_y = z + 1; m_y < number_of_bars; m_y++) {
                de = m_y - z;
                bars[m_y] = max(bars[z] - height_normalizer * pow(de, 2), bars[m_y]);
            }
        }
    } else if (monstercat > 0) {
        for (z = 0; z < number_of_bars; z++) {
            for (m_y = z - 1; m_y >= 0; m_y--) {
                de = z - m_y;
                bars[m_y] = max(bars[z] / pow(monstercat * 1.5, de), bars[m_y]);
            }
            for (m_y = z + 1; m_y < number_of_bars; m_y++) {
                de = m_y - z;
                bars[m_y] = max(bars[z] / pow(monstercat * 1.5, de), bars[m_y]);
            }
        }
    }
    return bars;
}

int main(int argc, char **argv) {
    if (argc != 9) {
        fprintf(stderr, "usage: %s bars layout autosens sensitivity noise_reduction monstercat "
                        "waves frames\n",
                argv[0]);
        return 2;
    }
    int number_of_bars = atoi(argv[1]);
    int stereo = !strcmp(argv[2], "stereo"), left = !strcmp(argv[2], "left"),
        right = !strcmp(argv[2], "right");
    int autosens = atoi(argv[3]);
    double sens = atoi(argv[4]) / 100.0;
    double noise_reduction = atof(argv[5]) / 100;
    double monstercat = atof(argv[6]);
    int waves = atoi(argv[7]), frames = atoi(argv[8]);
    int output_channels = stereo ? 2 : 1, audio_channels = 2, height = 65535;

    struct cava_plan *plan = cava_init(number_of_bars / output_channels, RATE, audio_channels,
                                       autosens, noise_reduction, 50, 8000);
    if (plan->status) {
        fprintf(stderr, "%s\n", plan->error_message);
        return 1;
    }
    int raw_number_of_bars = (number_of_bars / output_channels) * audio_channels;
    double *cava_out = calloc(raw_number_of_bars, sizeof(double));
    double cava_in[CHUNK * 2];
    float *bars_left = calloc(number_of_bars, sizeof(float));
    float *bars_right = calloc(number_of_bars, sizeof(float));
    float *bars_raw = calloc(number_of_bars, sizeof(float));
    int16_t samples[CHUNK * 2];

    for (int k = 0; k < frames; k++) {
        stimulus(samples, CHUNK, k * CHUNK);
        for (int i = 0; i < CHUNK * 2; i++)
            cava_in[i] = samples[i];
        cava_execute(cava_in, CHUNK * 2, cava_out, plan);

        for (int n = 0; n < raw_number_of_bars; n++) {
            cava_out[n] *= sens;
            if (cava_out[n] > 1.0)
                cava_out[n] = 1.0;
            else if (cava_out[n] < 0.0)
                cava_out[n] = 0.0;
            cava_out[n] *= height;
        }
        for (int n = 0; n < number_of_bars / output_channels; n++)
            bars_left[n] = cava_out[n];
        for (int n = 0; n < number_of_bars / output_channels; n++)
            bars_right[n] = cava_out[n + number_of_bars / output_channels];
        if (monstercat) {
            monstercat_filter(bars_left, number_of_bars / output_channels, waves, monstercat,
                              height);
            monstercat_filter(bars_right, number_of_bars / output_channels, waves, monstercat,
                              height);
        }
        for (int n = 0; n < number_of_bars; n++) {
            if (stereo) {
                if (n < number_of_bars / 2)
                    bars_raw[n] = bars_left[number_of_bars / 2 - n - 1];
                else
                    bars_raw[n] = bars_right[n - number_of_bars / 2];
            } else if (left) {
                bars_raw[n] = bars_left[n];
            } else if (right) {
                bars_raw[n] = bars_right[n];
            } else {
                bars_raw[n] = (bars_left[n] + bars_right[n]) / 2;
            }
        }
        for (int n = 0; n < number_of_bars; n++) {
            int f_limited = bars_raw[n];
            if (f_limited > (pow(2, 16) - 1))
                f_limited = pow(2, 16) - 1;
            int16_t buf_16 = f_limited;
            fwrite(&buf_16, sizeof(int16_t), 1, stdout);
        }
    }
    cava_destroy(plan);
    return 0;
}
