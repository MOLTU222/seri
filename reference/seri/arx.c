// Sequential integer ARX reconstruction (decoder side); bit-exact by construction.
#include <stdint.h>

// out[0..n) is written; hist points at out with P valid samples before it (zeros if none).
// acc0[i] = MA part already scaled by 2^q. aq[k] multiplies A[i-1-k].
void arx_decode(const int64_t *acc0, const int64_t *aq, int P, const int64_t *resid,
                int64_t *out, int64_t n, int q, int64_t lo, int64_t hi) {
    const int64_t rnd = (int64_t)1 << (q - 1);
    for (int64_t i = 0; i < n; i++) {
        int64_t acc = acc0[i];
        for (int k = 0; k < P; k++) acc += aq[k] * out[i - 1 - k];
        int64_t p = (acc + rnd) >> q;
        if (p < lo) p = lo;
        if (p > hi) p = hi;
        out[i] = p + resid[i];
    }
}

// ARX with extra sparse long-lag feedback taps: out[i] also gets lcoef[j] * out[i - loff[j]].
void arx_decode_lt(const int64_t *acc0, const int64_t *aq, int P, const int64_t *loff, const int64_t *lcoef, int L,
                   const int64_t *resid, int64_t *out, int64_t n, int q, int64_t lo, int64_t hi) {
    const int64_t rnd = (int64_t)1 << (q - 1);
    for (int64_t i = 0; i < n; i++) {
        int64_t acc = acc0[i];
        for (int k = 0; k < P; k++) acc += aq[k] * out[i - 1 - k];
        for (int j = 0; j < L; j++) acc += lcoef[j] * out[i - loff[j]];
        int64_t p = (acc + rnd) >> q;
        if (p < lo) p = lo;
        if (p > hi) p = hi;
        out[i] = p + resid[i];
    }
}

// Long integer FIR: y[i] = round(sum_k h[k] * x[i + k] / 2^q), x holds n + N - 1 samples.
void fir_int(const int32_t *x, const int32_t *h, int64_t N, int64_t *y, int64_t n, int q) {
    const int64_t rnd = (int64_t)1 << (q - 1);
    for (int64_t i = 0; i < n; i++) {
        const int32_t *xi = x + i;
        int64_t acc = 0;
        for (int64_t k = 0; k < N; k++) acc += (int64_t)h[k] * xi[k];
        y[i] = (acc + rnd) >> q;
    }
}

// Raw long FIR accumulation (no shift): y[i] = sum_k h[k] * x[i + k].
void fir_acc(const int32_t *x, const int32_t *h, int64_t N, int64_t *y, int64_t n) {
    for (int64_t i = 0; i < n; i++) {
        const int32_t *xi = x + i;
        int64_t acc = 0;
        for (int64_t k = 0; k < N; k++) acc += (int64_t)h[k] * xi[k];
        y[i] = acc;
    }
}

// Dense long feedback: out[i] = clip((acc0[i] + sum_{k=1..L} ga[k-1] * out[i-k] + rnd) >> q) + resid[i].
void ar_dense_decode(const int64_t *acc0, const int32_t *ga, int64_t L, const int64_t *resid,
                     int64_t *out, int64_t n, int q, int64_t lo, int64_t hi) {
    const int64_t rnd = (int64_t)1 << (q - 1);
    for (int64_t i = 0; i < n; i++) {
        int64_t acc = acc0[i];
        const int64_t *past = out + i - 1;
        for (int64_t k = 0; k < L; k++) acc += (int64_t)ga[k] * past[-k];
        int64_t p = (acc + rnd) >> q;
        if (p < lo) p = lo;
        if (p > hi) p = hi;
        out[i] = p + resid[i];
    }
}
