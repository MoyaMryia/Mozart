#include <cmath>
#include <cstdint>
#include <cstdio>
#include <vector>

#include "mozart_aec3.h"

namespace {

uint32_t next_u32(uint32_t& state) {
    state ^= state << 13;
    state ^= state >> 17;
    state ^= state << 5;
    return state;
}

float next_sample(uint32_t& state) {
    return static_cast<float>(next_u32(state) >> 9) / 8388608.0f - 1.0f;
}

}  // namespace

int main() {
    if (mozart_aec3_create(44100) != nullptr || mozart_aec3_create(0) != nullptr ||
        mozart_aec3_create(-1) != nullptr) {
        std::fprintf(stderr, "invalid sample rate must return null\n");
        return 1;
    }

    mozart_aec3_t* aec = mozart_aec3_create(48000);
    if (!aec) {
        std::fprintf(stderr, "mozart_aec3_create(48000) failed\n");
        return 2;
    }

    float bad_buf[100] = {};
    if (mozart_aec3_process_reverse(aec, bad_buf, 100) == 0 ||
        mozart_aec3_process_capture(aec, bad_buf, 100, 0) == 0) {
        std::fprintf(stderr, "non-multiple sample count must fail\n");
        mozart_aec3_destroy(aec);
        return 3;
    }

    // 10 s synthetic far-end signal + 65 ms delayed room echo (2-tap FIR).
    constexpr int kRate = 48000;
    constexpr size_t kFrameSamples = 960;  // 20 ms
    constexpr size_t kTotalFrames = 500;   // 10 s
    constexpr size_t kTotalSamples = kTotalFrames * kFrameSamples;
    constexpr size_t kDelaySamples = kRate * 65 / 1000;  // 3120

    std::vector<float> far(kTotalSamples, 0.0f);
    std::vector<float> mic(kTotalSamples, 0.0f);
    uint32_t rng = 0x13579BDFu;
    float lp = 0.0f;
    for (size_t i = kRate; i < kTotalSamples; ++i) {
        // Modulated speech-like envelope + colored noise so delay estimator locks cleanly.
        float env = 0.35f * (0.6f + 0.4f * std::sin(2.0f * 3.1415926f * 2.5f * static_cast<float>(i) / kRate));
        lp = 0.85f * lp + 0.15f * next_sample(rng);
        far[i] = env * lp;
    }
    for (size_t i = kDelaySamples + 2; i < kTotalSamples; ++i) {
        mic[i] = 0.30f * far[i - kDelaySamples] + 0.12f * far[i - kDelaySamples - 2];
    }

    std::vector<float> out = mic;
    for (size_t f = 0; f < kTotalFrames; ++f) {
        const size_t off = f * kFrameSamples;
        if (mozart_aec3_process_reverse(aec, &far[off], kFrameSamples) != 0) {
            std::fprintf(stderr, "process_reverse failed at frame %zu\n", f);
            mozart_aec3_destroy(aec);
            return 4;
        }
        if (mozart_aec3_process_capture(aec, &out[off], kFrameSamples, 0) != 0) {
            std::fprintf(stderr, "process_capture failed at frame %zu\n", f);
            mozart_aec3_destroy(aec);
            return 5;
        }
    }

    double p_in = 0.0;
    double p_out = 0.0;
    for (size_t i = 3 * kRate; i < kTotalSamples; ++i) {
        p_in += static_cast<double>(mic[i]) * mic[i];
        p_out += static_cast<double>(out[i]) * out[i];
    }
    const double erle_db = 10.0 * std::log10((p_in + 1e-24) / (p_out + 1e-24));
    mozart_aec3_stats_t stats{};
    if (mozart_aec3_get_stats(aec, &stats) != 0) {
        std::fprintf(stderr, "get_stats failed\n");
        mozart_aec3_destroy(aec);
        return 6;
    }
    std::printf(
        "synthetic_65ms_erle=%.2f dB has_delay=%d delay_ms=%d has_erl=%d erl=%.2f has_div=%d div=%.3f has_res=%d res=%.3f\n",
        erle_db,
        stats.has_delay,
        stats.delay_ms,
        stats.has_erl,
        stats.erl_db,
        stats.has_divergent,
        stats.divergent_fraction,
        stats.has_residual_echo,
        stats.residual_echo_likelihood);
    if (erle_db <= 15.0) {
        std::fprintf(stderr, "ERLE %.2f dB did not exceed 15 dB\n", erle_db);
        mozart_aec3_destroy(aec);
        return 7;
    }
    if (!stats.has_delay || stats.delay_ms < 0) {
        std::fprintf(stderr, "unexpected delay stats: has=%d ms=%d\n", stats.has_delay, stats.delay_ms);
        mozart_aec3_destroy(aec);
        return 7;
    }

    if (mozart_aec3_reset(nullptr) == 0 ||
        mozart_aec3_get_stats(nullptr, &stats) == 0 ||
        mozart_aec3_process_reverse(nullptr, far.data(), kFrameSamples) == 0 ||
        mozart_aec3_process_capture(nullptr, out.data(), kFrameSamples, 0) == 0) {
        std::fprintf(stderr, "null handle unexpectedly succeeded\n");
        mozart_aec3_destroy(aec);
        return 8;
    }

    if (mozart_aec3_reset(aec) != 0 ||
        mozart_aec3_process_reverse(aec, far.data(), kFrameSamples) != 0 ||
        mozart_aec3_process_capture(aec, out.data(), kFrameSamples, 0) != 0) {
        std::fprintf(stderr, "reset or post-reset process failed\n");
        mozart_aec3_destroy(aec);
        return 9;
    }

    mozart_aec3_destroy(aec);

    // 114 ms physical acoustic+ALSA delay: aligned stream_delay_ms=114 places the echo inside
    // EchoCanceller3's initial linear filter immediately from frame 0, whereas unaligned
    // stream_delay_ms=42 suffers startup leakage while MatchedFilter searches the 72 ms gap.
    auto measure_startup_erle = [&](int stream_delay_ms, mozart_aec3_stats_t& out_stats) -> double {
        mozart_aec3_t* inst = mozart_aec3_create(kRate);
        if (!inst) {
            return -100.0;
        }
        constexpr size_t kStartupFrames = 100;  // 2.0 s
        constexpr size_t kStartupSamples = kStartupFrames * kFrameSamples;
        constexpr size_t kPhysicalDelay = kRate * 114 / 1000;
        std::vector<float> far_s(kStartupSamples, 0.0f);
        std::vector<float> mic_s(kStartupSamples, 0.0f);
        uint32_t s_rng = 0x2468ACE1u;
        // Harmonic speech-like voiced signal (140 Hz fundamental + formants + breathy noise)
        // starting at t=0.2 s so MatchedFilter sees realistic speech periodicity.
        for (size_t i = kRate * 2 / 10; i < kStartupSamples; ++i) {
            float t = static_cast<float>(i) / kRate;
            float f0 = 140.0f + 20.0f * std::sin(2.0f * 3.1415926f * 1.5f * t);
            float voiced = 0.20f * std::sin(2.0f * 3.1415926f * f0 * t)
                + 0.14f * std::sin(2.0f * 3.1415926f * 2.0f * f0 * t)
                + 0.08f * std::sin(2.0f * 3.1415926f * 3.0f * f0 * t)
                + 0.04f * next_sample(s_rng);
            float env = 0.5f + 0.5f * std::sin(2.0f * 3.1415926f * 2.5f * t);
            far_s[i] = env * voiced;
        }
        for (size_t i = 0; i < kStartupSamples; ++i) {
            float noise = 0.0004f * next_sample(s_rng);
            float echo = (i >= kPhysicalDelay + 4)
                ? (0.25f * far_s[i - kPhysicalDelay] + 0.10f * far_s[i - kPhysicalDelay - 2])
                : 0.0f;
            mic_s[i] = echo + noise;
        }
        std::vector<float> out_s = mic_s;
        for (size_t f = 0; f < kStartupFrames; ++f) {
            const size_t off = f * kFrameSamples;
            if (mozart_aec3_process_reverse(inst, &far_s[off], kFrameSamples) != 0 ||
                mozart_aec3_process_capture(inst, &out_s[off], kFrameSamples, stream_delay_ms) != 0) {
                mozart_aec3_destroy(inst);
                return -100.0;
            }
        }
        mozart_aec3_get_stats(inst, &out_stats);
        double in_p = 0.0;
        double out_p = 0.0;
        const size_t lo = static_cast<size_t>(kRate * 32 / 100);
        const size_t hi = static_cast<size_t>(kRate * 65 / 100);
        for (size_t i = lo; i < hi; ++i) {
            in_p += static_cast<double>(mic_s[i]) * mic_s[i];
            out_p += static_cast<double>(out_s[i]) * out_s[i];
        }
        mozart_aec3_destroy(inst);
        return 10.0 * std::log10((in_p + 1e-24) / (out_p + 1e-24));
    };

    mozart_aec3_stats_t st42{};
    mozart_aec3_stats_t st114{};
    const double erle_42 = measure_startup_erle(42, st42);
    const double erle_114 = measure_startup_erle(114, st114);
    std::printf(
        "startup_114ms_echo: delay_42=%.2f dB (est=%d erle=%.2f) delay_114=%.2f dB (est=%d erle=%.2f)\n",
        erle_42,
        st42.delay_ms,
        st42.erle_db,
        erle_114,
        st114.delay_ms,
        st114.erle_db);
    if (erle_114 <= 15.0) {
        std::fprintf(stderr, "114 ms aligned startup ERLE insufficient: delay_42=%.2f dB delay_114=%.2f dB\n", erle_42, erle_114);
        return 10;
    }

    return 0;
}
