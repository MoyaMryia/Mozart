// test_rvc_calibrate.cpp — RVC 5 s 闭环试音校准全链路单测（无 GPU 依赖）
// ============================================================================
// 覆盖 SPEC-03 RVC_CALIBRATE (0x030A) 与 tools/simulate_rvc_calibrate.py：
//   1. SculptorParams::from_json_strict 严格类型与范围校验（拒布尔、拒越界、无 228.0f 回退）
//   2. capture_dry_frames 独立 RAII rvc-in.sock 采帧（丢弃错包、立即 close fd、不碰 rvc-out.sock）
//   3. Gates 1-8 边界（非有限、320 对齐、时长、削波、静音、数字零缺口、悬崖守卫、
//      Gate 6 噪声压垮 F0 优先、Gate 7、Gate 8 连续清唱 vs 10 Hz 次声轰鸣）
//   4. 21 场景确定性闭环对拍（S1..S21）+ 无 .index 回退 + protect/rms_mix 实时极性 + pre-limit P_clip
//   5. StreamSession + InferenceBackend 端到端集成（realtime front+decoder @32k/40k/48k
//      与 offline generator 动态/定长/分窗张量形状、sculptor.json 缺损快速失败、6s 超时 NotReady）

#include "control/stream_session.h"
#include "mozart/ctl.h"
#include "mozart/frame.h"
#include "rvc/calibrate.hpp"
#include "rvc/feature_extractor.hpp"
#include "rvc/index_search.hpp"
#include "rvc/inferencer.hpp"
#include "rvc/realtime_geometry.hpp"
#include "rvc/sculptor.hpp"
#include "transport/unix_dgram_stream.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <limits>
#include <memory>
#include <random>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

using namespace rvc;

namespace {

int g_fail = 0;
#define CHECK(cond, msg) do { \
    if (cond) std::printf("  ok  %s\n", msg); \
    else { std::printf("  FAIL %s\n", msg); ++g_fail; } } while (0)

constexpr double kPi = 3.14159265358979323846;
constexpr uint32_t kSr16k = 16000;
constexpr size_t kHop16k = 160;
constexpr size_t kNMels = 128;
constexpr size_t kEmbDim = 768;

struct TempDir {
    std::filesystem::path path;
    explicit TempDir(const char* prefix) {
        auto pattern = (std::filesystem::temp_directory_path()
                        / (std::string(prefix) + "-XXXXXX")).string();
        if (const char* created = ::mkdtemp(pattern.data())) {
            path = created;
        } else {
            throw std::runtime_error("mkdtemp failed");
        }
    }
    ~TempDir() {
        std::error_code ec;
        std::filesystem::remove_all(path, ec);
    }
};

// ---- 确定性 FFT 与合成工具（镜像 simulate_rvc_calibrate.py）----

void fft_radix2_d(std::vector<double>& re, std::vector<double>& im, bool inverse = false) {
    const size_t n = re.size();
    for (size_t i = 1, j = 0; i < n; ++i) {
        size_t bit = n >> 1;
        for (; j & bit; bit >>= 1) j ^= bit;
        j ^= bit;
        if (i < j) { std::swap(re[i], re[j]); std::swap(im[i], im[j]); }
    }
    for (size_t len = 2; len <= n; len <<= 1) {
        const double ang = (inverse ? 2.0 : -2.0) * kPi / static_cast<double>(len);
        const double w_re = std::cos(ang), w_im = std::sin(ang);
        for (size_t i = 0; i < n; i += len) {
            double cur_re = 1.0, cur_im = 0.0;
            for (size_t k = 0; k < len / 2; ++k) {
                const double u_re = re[i + k], u_im = im[i + k];
                const double v_re = re[i + k + len / 2] * cur_re - im[i + k + len / 2] * cur_im;
                const double v_im = re[i + k + len / 2] * cur_im + im[i + k + len / 2] * cur_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + len / 2] = u_re - v_re;
                im[i + k + len / 2] = u_im - v_im;
                const double n_re = cur_re * w_re - cur_im * w_im;
                cur_im = cur_re * w_im + cur_im * w_re;
                cur_re = n_re;
            }
        }
    }
    if (inverse) {
        const double inv_n = 1.0 / static_cast<double>(n);
        for (size_t i = 0; i < n; ++i) {
            re[i] *= inv_n;
            im[i] *= inv_n;
        }
    }
}

size_t next_pow2(size_t v) {
    size_t p = 1;
    while (p < v) p <<= 1;
    return p;
}

std::vector<float> synth_singing_or_speech(
    double f0_base,
    double duration_s = 5.0,
    double vibrato_cents = 35.0,
    std::vector<std::pair<double, double>> voiced_spans = {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
    std::vector<std::pair<double, double>> consonant_spans = {
        {0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
    double noise_rms = 0.0015,
    double amp = 0.28,
    bool wide_dynamics = false,
    uint64_t seed = 101
) {
    std::mt19937_64 rng(seed);
    std::normal_distribution<double> normal(0.0, 1.0);
    const size_t n = static_cast<size_t>(std::llround(duration_s * kSr16k));
    std::vector<double> x(n);
    for (size_t i = 0; i < n; ++i) x[i] = normal(rng) * noise_rms;

    std::vector<double> phase(n);
    double acc = 0.0;
    for (size_t i = 0; i < n; ++i) {
        const double t = static_cast<double>(i) / kSr16k;
        const double vib = std::pow(2.0, (vibrato_cents * std::sin(2.0 * kPi * 5.2 * t)) / 1200.0);
        acc += 2.0 * kPi * (f0_base * vib) / kSr16k;
        phase[i] = acc;
    }

    std::vector<double> voiced_sig(n, 0.0);
    const int max_h = std::min(18, static_cast<int>(6500.0 / std::max(f0_base, 60.0)));
    double max_v = 0.0;
    for (int k = 1; k <= max_h; ++k) {
        const double fk = k * f0_base;
        const double g1 = std::exp(-std::pow((fk - 520.0) / 260.0, 2));
        const double g2 = 0.65 * std::exp(-std::pow((fk - 1450.0) / 380.0, 2));
        const double w = (0.30 + g1 + g2) / std::pow(static_cast<double>(k), 0.75);
        for (size_t i = 0; i < n; ++i) {
            voiced_sig[i] += w * std::sin(static_cast<double>(k) * phase[i]);
        }
    }
    for (double v : voiced_sig) max_v = std::max(max_v, std::fabs(v));
    const double inv_v = 1.0 / (max_v + 1e-6);
    for (double& v : voiced_sig) v *= inv_v;

    for (const auto& [s_sec, e_sec] : voiced_spans) {
        const size_t i0 = static_cast<size_t>(std::max<long>(0, std::llround(s_sec * kSr16k)));
        const size_t i1 = std::min(n, static_cast<size_t>(std::max<long>(0, std::llround(e_sec * kSr16k))));
        if (i1 <= i0) continue;
        const size_t len = i1 - i0;
        const size_t fade = std::min<size_t>(400, len / 4);
        const double local_amp = (wide_dynamics && s_sec > 1.0) ? (amp * 0.25) : amp;
        for (size_t j = 0; j < len; ++j) {
            double env = 1.0;
            if (fade > 0) {
                if (j < fade) env = static_cast<double>(j) / static_cast<double>(std::max<size_t>(1, fade - 1));
                else if (j >= len - fade) env = static_cast<double>(len - 1 - j) / static_cast<double>(std::max<size_t>(1, fade - 1));
            }
            x[i0 + j] += local_amp * env * voiced_sig[i0 + j];
        }
    }

    // Sibilant fricatives (3.8..7.6 kHz bandpass via FFT)
    const size_t n_fft = next_pow2(n);
    std::vector<double> fr_re(n_fft, 0.0), fr_im(n_fft, 0.0);
    for (size_t i = 0; i < n; ++i) fr_re[i] = normal(rng);
    fft_radix2_d(fr_re, fr_im, false);
    for (size_t k = 0; k < n_fft; ++k) {
        const size_t k_sym = k <= n_fft / 2 ? k : n_fft - k;
        const double fk = static_cast<double>(k_sym) * kSr16k / static_cast<double>(n_fft);
        const double bp = (fk >= 3800.0 && fk <= 7600.0) ? 1.0 : 0.04;
        fr_re[k] *= bp;
        fr_im[k] *= bp;
    }
    fft_radix2_d(fr_re, fr_im, true);
    double sum_sq = 0.0;
    for (size_t i = 0; i < n; ++i) sum_sq += fr_re[i] * fr_re[i];
    const double sib_std = std::sqrt(sum_sq / static_cast<double>(n)) + 1e-6;
    for (const auto& [s_sec, e_sec] : consonant_spans) {
        const size_t i0 = static_cast<size_t>(std::max<long>(0, std::llround(s_sec * kSr16k)));
        const size_t i1 = std::min(n, static_cast<size_t>(std::max<long>(0, std::llround(e_sec * kSr16k))));
        for (size_t i = i0; i < i1; ++i) {
            x[i] += (amp * 0.30) * (fr_re[i] / sib_std);
        }
    }

    std::vector<float> out(n);
    for (size_t i = 0; i < n; ++i) {
        out[i] = static_cast<float>(std::clamp(x[i], -0.9999, 0.9999));
    }
    return out;
}

std::vector<double> compute_frame_rms_db(const std::vector<float>& audio) {
    const size_t n_frames = audio.size() / kHop16k;
    std::vector<double> out(n_frames);
    for (size_t t = 0; t < n_frames; ++t) {
        const size_t c = t * kHop16k;
        const size_t s = c >= 160 ? c - 160 : 0;
        const size_t e = std::min(audio.size(), c + 160);
        double sq = 0.0;
        for (size_t i = s; i < e; ++i) {
            const double v = audio[i];
            sq += v * v;
        }
        out[t] = 20.0 * std::log10(std::max(std::sqrt(sq / static_cast<double>(e - s)), 1e-12));
    }
    return out;
}

std::vector<float> sim_extract_f0_100hz(const std::vector<float>& audio_hpf, const std::vector<double>& frame_e_db) {
    const size_t n_frames = frame_e_db.size();
    std::vector<float> f0(n_frames, 0.0f);
    constexpr size_t kTauMin = 14;
    constexpr size_t kTauMax = 320;
    constexpr size_t kIntLen = 320;
    constexpr size_t kFrameLen = kIntLen + kTauMax;
    constexpr size_t kHalf = kFrameLen / 2;
    constexpr size_t kFftAcf = 1024;
    constexpr size_t kFftSpec = 512;

    std::vector<double> padded(audio_hpf.size() + 2 * kHalf, 0.0);
    for (size_t i = 0; i < audio_hpf.size(); ++i) padded[kHalf + i] = audio_hpf[i];

    std::vector<double> hann512(kFftSpec);
    for (size_t i = 0; i < kFftSpec; ++i) {
        hann512[i] = 0.5 * (1.0 - std::cos(2.0 * kPi * static_cast<double>(i) / (kFftSpec - 1)));
    }

    std::vector<double> re_s(kFftSpec), im_s(kFftSpec);
    std::vector<double> rx(kFftAcf), ix(kFftAcf), ry(kFftAcf), iy(kFftAcf), rp(kFftAcf), ip(kFftAcf);
    std::vector<double> cum_sq(kFrameLen + 1, 0.0);
    std::vector<double> cmndf(kTauMax + 1, 1.0);

    for (size_t t = 0; t < n_frames; ++t) {
        if (frame_e_db[t] <= -55.0) continue;
        const double* buf = padded.data() + t * kHop16k;
        double e_base = 0.0;
        for (size_t j = 0; j < kIntLen; ++j) e_base += buf[j] * buf[j];
        if (e_base <= 1e-10) continue;

        for (size_t i = 0; i < kFftSpec; ++i) { re_s[i] = buf[i] * hann512[i]; im_s[i] = 0.0; }
        fft_radix2_d(re_s, im_s, false);
        double lf_e = 0.0, hf_e = 0.0, tot_e = 0.0;
        for (size_t k = 2; k <= kFftSpec / 2; ++k) {
            const double p = re_s[k] * re_s[k] + im_s[k] * im_s[k];
            tot_e += p;
            if (k < 39) lf_e += p;
            if (k >= 112 && k < 256) hf_e += p;
        }
        if (lf_e < 0.25 * hf_e && lf_e < 0.12 * tot_e) continue;

        cum_sq[0] = 0.0;
        for (size_t i = 0; i < kFrameLen; ++i) cum_sq[i + 1] = cum_sq[i] + buf[i] * buf[i];

        std::fill(rx.begin(), rx.end(), 0.0); std::fill(ix.begin(), ix.end(), 0.0);
        std::fill(ry.begin(), ry.end(), 0.0); std::fill(iy.begin(), iy.end(), 0.0);
        for (size_t i = 0; i < kIntLen; ++i) rx[i] = buf[i];
        for (size_t i = 0; i < kFrameLen; ++i) ry[i] = buf[i];
        fft_radix2_d(rx, ix, false);
        fft_radix2_d(ry, iy, false);
        for (size_t k = 0; k < kFftAcf; ++k) {
            rp[k] = rx[k] * ry[k] + ix[k] * iy[k];
            ip[k] = -(rx[k] * iy[k] - ix[k] * ry[k]);
        }
        fft_radix2_d(rp, ip, false);

        double running = 0.0;
        double global_min = 1.0;
        size_t min_tau = kTauMin;
        for (size_t tau = 1; tau <= kTauMax; ++tau) {
            const double acf = rp[tau] / static_cast<double>(kFftAcf);
            const double d = std::max(0.0, e_base + (cum_sq[tau + kIntLen] - cum_sq[tau]) - 2.0 * acf);
            running += d;
            cmndf[tau] = running > 1e-12 ? (d * static_cast<double>(tau) / running) : 1.0;
            if (tau >= kTauMin && cmndf[tau] < global_min) {
                global_min = cmndf[tau];
                min_tau = tau;
            }
        }
        if (global_min >= 0.30) continue;
        const double thresh = global_min < 0.15 ? 0.15 : std::min(0.30, global_min + 0.05);
        size_t chosen_tau = min_tau;
        for (size_t tau = kTauMin + 1; tau < kTauMax; ++tau) {
            if (cmndf[tau] <= thresh && cmndf[tau] <= cmndf[tau - 1] && cmndf[tau] <= cmndf[tau + 1]) {
                chosen_tau = tau;
                break;
            }
        }
        double tau_ref = static_cast<double>(chosen_tau);
        if (chosen_tau >= 1 && chosen_tau < kTauMax) {
            const double s0 = cmndf[chosen_tau - 1], s1 = cmndf[chosen_tau], s2 = cmndf[chosen_tau + 1];
            const double denom = 2.0 * (s0 - 2.0 * s1 + s2);
            const double delta = std::fabs(denom) > 1e-12 ? std::clamp((s0 - s2) / denom, -0.5, 0.5) : 0.0;
            tau_ref += delta;
        }
        const double hz = static_cast<double>(kSr16k) / tau_ref;
        if (hz >= 50.0 && hz <= 1100.0) f0[t] = static_cast<float>(hz);
    }

    std::vector<float> cleaned = f0;
    for (size_t t = 0; t < n_frames; ++t) {
        if (f0[t] <= 0.0f) continue;
        const float left = t > 0 ? f0[t - 1] : 0.0f;
        const float right = t + 1 < n_frames ? f0[t + 1] : 0.0f;
        if (left <= 0.0f && right <= 0.0f) { cleaned[t] = 0.0f; continue; }
        std::vector<float> nbrs;
        for (size_t k = (t >= 2 ? t - 2 : 0); k < std::min(n_frames, t + 3); ++k) {
            if (f0[k] > 0.0f) nbrs.push_back(f0[k]);
        }
        if (nbrs.size() >= 3) {
            std::sort(nbrs.begin(), nbrs.end());
            const float med = nbrs[nbrs.size() / 2];
            if (std::fabs(f0[t] - 2.0f * med) < 0.15f * 2.0f * med
                || std::fabs(2.0f * f0[t] - med) < 0.15f * med) {
                cleaned[t] = med;
            }
        }
    }
    return cleaned;
}

// 768 x 256 正交投影矩阵（Gram-Schmidt QR）
struct MelProjection {
    std::vector<float> enc; // 768 x 256
    MelProjection() : enc(kEmbDim * 2 * kNMels, 0.0f) {
        std::mt19937_64 rng(20261204);
        std::normal_distribution<double> normal(0.0, 1.0);
        std::vector<double> cols(2 * kNMels * kEmbDim);
        for (double& v : cols) v = normal(rng);
        // Modified Gram-Schmidt on 256 columns of length 768
        for (size_t c = 0; c < 2 * kNMels; ++c) {
            double* col = cols.data() + c * kEmbDim;
            for (size_t prev = 0; prev < c; ++prev) {
                const double* p = cols.data() + prev * kEmbDim;
                double dot = 0.0;
                for (size_t r = 0; r < kEmbDim; ++r) dot += col[r] * p[r];
                for (size_t r = 0; r < kEmbDim; ++r) col[r] -= dot * p[r];
            }
            double sq = 0.0;
            for (size_t r = 0; r < kEmbDim; ++r) sq += col[r] * col[r];
            const double inv = 1.0 / std::sqrt(std::max(sq, 1e-12));
            for (size_t r = 0; r < kEmbDim; ++r) {
                col[r] *= inv;
                enc[r * (2 * kNMels) + c] = static_cast<float>(col[r]);
            }
        }
    }
};

const MelProjection& mel_proj() {
    static const MelProjection proj;
    return proj;
}

std::vector<float> sim_extract_features_50hz(const std::vector<float>& mel_100hz, size_t n_frames) {
    const size_t n_50 = n_frames / 2;
    std::vector<float> feats(n_50 * kEmbDim, 0.0f);
    if (n_50 == 0) return feats;
    std::vector<float> mel_pair(n_50 * kNMels);
    for (size_t k = 0; k < n_50; ++k) {
        for (size_t m = 0; m < kNMels; ++m) {
            mel_pair[k * kNMels + m] = 0.5f * (mel_100hz[(2 * k) * kNMels + m]
                                             + mel_100hz[(2 * k + 1) * kNMels + m]);
        }
    }
    const auto& enc = mel_proj().enc;
    for (size_t k = 0; k < n_50; ++k) {
        std::array<float, 2 * kNMels> f256{};
        for (size_t m = 0; m < kNMels; ++m) {
            f256[m] = (mel_pair[k * kNMels + m] + 6.5f) * 0.28f;
            f256[kNMels + m] = (k > 0 ? (mel_pair[k * kNMels + m] - mel_pair[(k - 1) * kNMels + m]) : 0.0f) * 0.35f;
        }
        double norm_sq = 0.0;
        for (size_t r = 0; r < kEmbDim; ++r) {
            double acc = 0.0;
            const float* row = enc.data() + r * (2 * kNMels);
            for (size_t c = 0; c < 2 * kNMels; ++c) acc += row[c] * f256[c];
            feats[k * kEmbDim + r] = static_cast<float>(acc);
            norm_sq += acc * acc;
        }
        const double norm = std::sqrt(norm_sq);
        const double scale = norm > 1e-4 ? 7.0 / std::max(norm, 2.5) : 1.0;
        for (size_t r = 0; r < kEmbDim; ++r) feats[k * kEmbDim + r] = static_cast<float>(feats[k * kEmbDim + r] * scale);
    }
    return feats;
}

std::vector<float> sim_decode_mel(const std::vector<float>& feats_100hz, size_t n_frames) {
    const auto& enc = mel_proj().enc;
    std::vector<float> mel(n_frames * kNMels, 0.0f);
    for (size_t t = 0; t < n_frames; ++t) {
        const float* f = feats_100hz.data() + t * kEmbDim;
        for (size_t m = 0; m < kNMels; ++m) {
            double acc = 0.0;
            for (size_t r = 0; r < kEmbDim; ++r) acc += f[r] * enc[r * (2 * kNMels) + m];
            mel[t * kNMels + m] = static_cast<float>(acc / 0.28 - 6.5);
        }
    }
    return mel;
}

std::vector<float> sim_synthesize_vocoder(
    const std::vector<float>& x_16k,
    const std::vector<float>& pitchf_100hz,
    const std::vector<float>& feats_100hz,
    const std::vector<float>& unindexed_100hz,
    const std::vector<float>& mel_100hz,
    const std::vector<double>& frame_e_db,
    double vocoder_gain_offset_db = 0.0,
    double vocoder_compression = 0.30,
    double target_f0_hz = 200.0
) {
    const size_t n_samples = x_16k.size();
    const size_t n_frames = pitchf_100hz.size();
    std::mt19937_64 rng(1234);
    std::normal_distribution<double> normal(0.0, 1.0);

    std::vector<double> shift_ratio(n_frames, 0.0);
    for (size_t t = 0; t < n_frames; ++t) {
        double d_sq = 0.0, n_sq = 0.0;
        for (size_t c = 0; c < kEmbDim; ++c) {
            const double u = unindexed_100hz[t * kEmbDim + c];
            const double d = feats_100hz[t * kEmbDim + c] - u;
            d_sq += d * d;
            n_sq += u * u;
        }
        shift_ratio[t] = std::clamp(std::sqrt(d_sq) / std::max(std::sqrt(n_sq), 1e-4), 0.0, 1.5);
    }

    const auto mel_dec = sim_decode_mel(feats_100hz, n_frames);
    const auto mel_dec_unidx = sim_decode_mel(unindexed_100hz, n_frames);
    std::vector<double> voiced_es;
    for (size_t t = 0; t < n_frames; ++t) if (pitchf_100hz[t] > 0.0f) voiced_es.push_back(frame_e_db[t]);
    double med_voiced_e = -22.0;
    if (!voiced_es.empty()) {
        std::sort(voiced_es.begin(), voiced_es.end());
        med_voiced_e = voiced_es[voiced_es.size() / 2];
    }

    constexpr size_t kFftVoc = 512;
    constexpr size_t kBins = kFftVoc / 2 + 1;
    std::vector<double> mel_centers(kNMels);
    const double mmin = 2595.0 * std::log10(1.0 + 30.0 / 700.0);
    const double mmax = 2595.0 * std::log10(1.0 + 8000.0 / 700.0);
    for (size_t m = 0; m < kNMels; ++m) {
        mel_centers[m] = 700.0 * (std::pow(10.0, (mmin + (mmax - mmin) * static_cast<double>(m + 1) / (kNMels + 1)) / 2595.0) - 1.0);
    }
    std::vector<double> hann_voc(kFftVoc);
    for (size_t i = 0; i < kFftVoc; ++i) {
        hann_voc[i] = 0.5 * (1.0 - std::cos(2.0 * kPi * static_cast<double>(i) / (kFftVoc - 1)));
    }

    std::vector<double> out(n_samples + kFftVoc, 0.0);
    double phase = 0.0, bleed_phase = 0.0;
    std::vector<double> re(kFftVoc), im(kFftVoc);

    for (size_t t = 0; t < n_frames; ++t) {
        const double comp_e = med_voiced_e + (1.0 - vocoder_compression) * (frame_e_db[t] - med_voiced_e);
        const double env_gain_db = (comp_e - frame_e_db[t]) + vocoder_gain_offset_db;
        std::array<double, kNMels> mel_eff{};
        for (size_t m = 0; m < kNMels; ++m) {
            double v = mel_100hz[t * kNMels + m]
                + 0.45 * (mel_dec[t * kNMels + m] - mel_dec_unidx[t * kNMels + m])
                + env_gain_db / 8.6858896;
            if (pitchf_100hz[t] <= 0.0f) {
                const double tilt = m < 45 ? 1.8 : (m > 96 ? -2.4 : -0.3);
                v += shift_ratio[t] * tilt;
            }
            mel_eff[m] = v;
        }

        std::array<double, kBins> spec_env{};
        for (size_t b = 0; b < kBins; ++b) {
            const double fk = static_cast<double>(b) * kSr16k / static_cast<double>(kFftVoc);
            double interp = mel_eff.back();
            if (fk <= mel_centers.front()) interp = mel_eff.front();
            else if (fk < mel_centers.back()) {
                auto it = std::upper_bound(mel_centers.begin(), mel_centers.end(), fk);
                const size_t hi = static_cast<size_t>(it - mel_centers.begin());
                const size_t lo = hi - 1;
                const double frac = (fk - mel_centers[lo]) / (mel_centers[hi] - mel_centers[lo]);
                interp = mel_eff[lo] * (1.0 - frac) + mel_eff[hi] * frac;
            }
            spec_env[b] = std::exp(std::clamp(interp, -11.5, 4.5));
        }

        std::array<double, kFftVoc> exc{};
        if (pitchf_100hz[t] > 0.0f) {
            const double f0 = pitchf_100hz[t];
            const double omega = 2.0 * kPi * f0 / kSr16k;
            const int max_h = std::min(20, static_cast<int>((kSr16k * 0.48) / std::max(f0, 40.0)));
            for (size_t i = 0; i < kFftVoc; ++i) {
                const double n_val = normal(rng) * 0.25;
                const double ph = phase + omega * static_cast<double>(i);
                double harm = 0.0;
                for (int k = 1; k <= max_h; ++k) harm += std::cos(k * ph) / std::pow(static_cast<double>(k), 0.85);
                exc[i] = harm * 0.35 + 0.12 * n_val;
            }
            phase = std::fmod(phase + omega * kHop16k, 2.0 * kPi);
        } else {
            const double bleed = std::min(1.0, shift_ratio[t] * 1.15);
            const double omega_b = 2.0 * kPi * std::clamp(target_f0_hz, 110.0, 260.0) / kSr16k;
            for (size_t i = 0; i < kFftVoc; ++i) {
                const double n_val = normal(rng) * 0.25;
                const double ph = bleed_phase + omega_b * static_cast<double>(i);
                const double b_sig = 0.55 * std::cos(ph) + 0.35 * std::cos(2.0 * ph) + 0.20 * std::cos(3.0 * ph);
                exc[i] = (1.0 - 0.35 * bleed) * n_val + (0.65 * bleed) * b_sig;
            }
            bleed_phase = std::fmod(bleed_phase + omega_b * kHop16k, 2.0 * kPi);
        }

        for (size_t i = 0; i < kFftVoc; ++i) { re[i] = exc[i] * hann_voc[i]; im[i] = 0.0; }
        fft_radix2_d(re, im, false);
        double mag2_sum = 0.0;
        for (size_t b = 0; b < kBins; ++b) mag2_sum += re[b] * re[b] + im[b] * im[b];
        const double x_rms = std::sqrt(mag2_sum / static_cast<double>(kBins)) + 1e-6;
        for (size_t b = 0; b < kBins; ++b) {
            const double gain = spec_env[b] / x_rms;
            re[b] *= gain;
            im[b] *= gain;
            if (b > 0 && b < kFftVoc / 2) {
                re[kFftVoc - b] = re[b];
                im[kFftVoc - b] = -im[b];
            }
        }
        fft_radix2_d(re, im, true);
        const size_t start = t * kHop16k;
        for (size_t i = 0; i < kFftVoc; ++i) out[start + i] += (re[i] * hann_voc[i]) * 3.8;
    }

    std::vector<float> res(n_samples);
    for (size_t i = 0; i < n_samples; ++i) res[i] = static_cast<float>(out[i]);
    return res;
}

void write_faiss_ivf_index(
    const std::filesystem::path& path,
    uint32_t dim,
    const std::vector<float>& centroids,
    uint32_t nlist,
    const std::vector<float>& codes,
    uint32_t vecs_per_list
) {
    std::ofstream out(path, std::ios::binary);
    const auto bin = [&out](auto v) { out.write(reinterpret_cast<const char*>(&v), sizeof(v)); };
    const int64_t ntotal = static_cast<int64_t>(nlist) * vecs_per_list;
    auto hdr = [&](const char* tag, int64_t rows) {
        out.write(tag, 4);
        bin(static_cast<int32_t>(dim));
        bin(rows);
        bin(int64_t{0x100000});
        bin(int64_t{0x100000});
        bin(uint8_t{1});
        bin(int32_t{1});
    };
    hdr("IwFl", ntotal);
    bin(static_cast<int64_t>(nlist));
    bin(int64_t{1});
    hdr("IxF2", static_cast<int64_t>(nlist));
    bin(static_cast<int64_t>(nlist) * dim);
    out.write(reinterpret_cast<const char*>(centroids.data()),
              static_cast<std::streamsize>(centroids.size() * sizeof(float)));
    bin(uint8_t{0});
    bin(int64_t{0});
    out.write("ilar", 4);
    bin(static_cast<int64_t>(nlist));
    bin(static_cast<int64_t>(dim) * 4);
    out.write("full", 4);
    bin(static_cast<int64_t>(nlist));
    for (uint32_t i = 0; i < nlist; ++i) bin(static_cast<int64_t>(vecs_per_list));
    for (uint32_t i = 0; i < nlist; ++i) {
        const float* list_ptr = codes.data() + static_cast<size_t>(i) * vecs_per_list * dim;
        out.write(reinterpret_cast<const char*>(list_ptr),
                  static_cast<std::streamsize>(vecs_per_list * dim * sizeof(float)));
        for (uint32_t j = 0; j < vecs_per_list; ++j) {
            bin(static_cast<int64_t>(i) * vecs_per_list + j);
        }
    }
    if (!out) throw std::runtime_error("failed writing synthetic index");
}

std::unique_ptr<IndexSearch> build_synthetic_ivf_index(
    const std::filesystem::path& tmp_path,
    const std::vector<float>& ref_audio,
    double speaker_shift_scale,
    uint64_t seed
) {
    std::mt19937_64 rng(seed);
    std::normal_distribution<double> normal(0.0, 1.0);
    const auto hpf = RVCInferencer::highpass_48hz(ref_audio);
    const auto fe = compute_frame_rms_db(ref_audio);
    const size_t n_frames = fe.size();
    const auto mel = FeatureExtractor::compute_mel(hpf, kSr16k, kNMels, 1024, kHop16k);
    const auto f0 = sim_extract_f0_100hz(hpf, fe);
    const auto feats_50 = sim_extract_features_50hz(mel, n_frames);
    const size_t n_50 = feats_50.size() / kEmbDim;

    std::vector<size_t> anchors;
    for (size_t k = 0; k < n_50; ++k) if (f0[2 * k] > 0.0f) anchors.push_back(k);
    if (anchors.empty()) for (size_t k = 0; k < n_50; ++k) anchors.push_back(k);

    std::vector<double> timbre_dir(kEmbDim);
    double td_sq = 0.0;
    for (size_t c = 0; c < kEmbDim; ++c) { timbre_dir[c] = normal(rng); td_sq += timbre_dir[c] * timbre_dir[c]; }
    const double td_inv = 1.0 / (std::sqrt(td_sq) + 1e-12);
    for (double& v : timbre_dir) v *= td_inv;

    std::array<float, 2 * kNMels> vowel_256{};
    for (size_t m = 0; m < kNMels; ++m) vowel_256[m] = m < 45 ? 0.9f : -0.7f;
    std::vector<double> vowel_768(kEmbDim, 0.0);
    double vw_sq = 0.0;
    const auto& enc = mel_proj().enc;
    for (size_t r = 0; r < kEmbDim; ++r) {
        double acc = 0.0;
        for (size_t m = 0; m < kNMels; ++m) acc += enc[r * (2 * kNMels) + m] * vowel_256[m];
        vowel_768[r] = acc;
        vw_sq += acc * acc;
    }
    const double vw_inv = 1.0 / (std::sqrt(vw_sq) + 1e-12);
    std::vector<double> shift_vec(kEmbDim);
    double sv_sq = 0.0;
    for (size_t c = 0; c < kEmbDim; ++c) {
        shift_vec[c] = 0.75 * timbre_dir[c] + 0.25 * (vowel_768[c] * vw_inv);
        sv_sq += shift_vec[c] * shift_vec[c];
    }
    const double sv_inv = 1.0 / (std::sqrt(sv_sq) + 1e-12);
    for (double& v : shift_vec) v *= sv_inv;

    constexpr uint32_t kNlist = 16;
    constexpr uint32_t kVecsPerList = 16;
    std::vector<float> centroids(kNlist * kEmbDim);
    for (uint32_t i = 0; i < kNlist; ++i) {
        const size_t ak = anchors[(static_cast<size_t>(i) * anchors.size()) / kNlist];
        double n_sq = 0.0;
        for (size_t c = 0; c < kEmbDim; ++c) {
            const double v = feats_50[ak * kEmbDim + c]
                + (speaker_shift_scale * 7.0) * shift_vec[c]
                + normal(rng) * 0.08;
            centroids[i * kEmbDim + c] = static_cast<float>(v);
            n_sq += v * v;
        }
        const double scale = 7.0 / (std::sqrt(n_sq) + 1e-12);
        for (size_t c = 0; c < kEmbDim; ++c) centroids[i * kEmbDim + c] = static_cast<float>(centroids[i * kEmbDim + c] * scale);
    }

    std::vector<float> codes(kNlist * kVecsPerList * kEmbDim);
    for (uint32_t i = 0; i < kNlist; ++i) {
        for (uint32_t j = 0; j < kVecsPerList; ++j) {
            float* dst = codes.data() + (static_cast<size_t>(i) * kVecsPerList + j) * kEmbDim;
            for (size_t c = 0; c < kEmbDim; ++c) {
                dst[c] = centroids[i * kEmbDim + c] + static_cast<float>(normal(rng) * 0.04);
            }
        }
    }

    write_faiss_ivf_index(tmp_path, kEmbDim, centroids, kNlist, codes, kVecsPerList);
    auto idx = std::make_unique<IndexSearch>();
    if (!idx->load(tmp_path, kEmbDim)) throw std::runtime_error("synthetic index load failed");
    return idx;
}

CalibrationEngineOps make_sim_ops(
    const std::vector<float>& raw_audio,
    double vocoder_gain_offset_db = 0.0,
    double vocoder_compression = 0.30,
    double target_f0_hz = 200.0
) {
    struct Shared {
        std::vector<double> frame_e_db;
        std::vector<float> mel_100;
        std::vector<float> unidx_100;
        std::vector<float> x_16k;
    };
    auto st = std::make_shared<Shared>();
    st->x_16k = raw_audio;
    st->frame_e_db = compute_frame_rms_db(raw_audio);

    CalibrationEngineOps ops;
    ops.extract_f0_100hz = [st](const std::vector<float>& hpf) {
        return sim_extract_f0_100hz(hpf, st->frame_e_db);
    };
    ops.extract_features_50hz = [st](const std::vector<float>& hpf) {
        const size_t n_frames = st->frame_e_db.size();
        auto mel = FeatureExtractor::compute_mel(hpf, kSr16k, kNMels, 1024, kHop16k);
        if (mel.size() > n_frames * kNMels) mel.resize(n_frames * kNMels);
        st->mel_100 = mel;
        auto feats_50 = sim_extract_features_50hz(mel, n_frames);
        st->unidx_100 = RVCInferencer::upsample_features(feats_50, n_frames, kEmbDim);
        return feats_50;
    };
    ops.synthesize = [st, vocoder_gain_offset_db, vocoder_compression, target_f0_hz](
        const std::vector<float>& feats_100,
        const std::vector<float>& pitchf_100,
        const std::vector<int64_t>&
    ) {
        return sim_synthesize_vocoder(
            st->x_16k, pitchf_100, feats_100, st->unidx_100, st->mel_100,
            st->frame_e_db, vocoder_gain_offset_db, vocoder_compression, target_f0_hz);
    };
    return ops;
}

bool send_dgram_packet(const std::filesystem::path& path, const uint8_t* data, size_t len) {
    const int fd = ::socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    sockaddr_un addr{};
    addr.sun_family = AF_UNIX;
    std::strncpy(addr.sun_path, path.c_str(), sizeof(addr.sun_path) - 1);
    const socklen_t alen = static_cast<socklen_t>(
        offsetof(sockaddr_un, sun_path) + path.native().size() + 1);
    for (int retry = 0; retry < 50; ++retry) {
        const ssize_t sent = ::sendto(fd, data, len, 0, reinterpret_cast<const sockaddr*>(&addr), alen);
        if (sent == static_cast<ssize_t>(len)) {
            ::close(fd);
            return true;
        }
        if (errno == ENOENT || errno == ECONNREFUSED || errno == EAGAIN || errno == ENOBUFS) {
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
            continue;
        }
        break;
    }
    ::close(fd);
    return false;
}

void send_input_frames(const std::filesystem::path& path, const std::vector<float>& pcm, size_t count) {
    uint8_t pkt[kInputPacketBytes];
    for (size_t i = 0; i < count; ++i) {
        mozart_input_frame_t frame{};
        frame.meta.pts_ns = static_cast<uint64_t>(i) * 20'000'000ULL;
        frame.meta.frame_idx = static_cast<uint32_t>(i);
        const size_t off = (i * MOZART_INPUT_SAMPLES) % pcm.size();
        for (size_t s = 0; s < MOZART_INPUT_SAMPLES; ++s) {
            frame.pcm[s] = pcm[(off + s) % pcm.size()];
        }
        encode_input_packet(frame, pkt, sizeof(pkt));
        if (!send_dgram_packet(path, pkt, sizeof(pkt))) {
            return;
        }
        if ((i & 31) == 31) std::this_thread::sleep_for(std::chrono::milliseconds(1));
    }
}

// ---- Stub IEngine + Stub FeatureExtractor for StreamSession + InferenceBackend ----

struct RecordedCalls {
    std::vector<std::vector<OnnxInput>> front_calls;
    std::vector<std::vector<OnnxInput>> decoder_calls;
    std::vector<std::vector<OnnxInput>> generator_calls;
};

class CalibStubEngine final : public IEngine {
public:
    CalibStubEngine(std::string role, uint32_t model_sr, int64_t gen_frames, int64_t gen_max,
                    uint32_t emb_dim, RecordedCalls& rec)
        : role_(std::move(role)), model_sr_(model_sr), gen_frames_(gen_frames),
          gen_max_(gen_max), emb_dim_(emb_dim), rec_(rec) {}

    bool load(const std::filesystem::path&) override { return true; }
    bool loaded() const override { return true; }
    void unload() override {}
    std::optional<OnnxInput::Type> input_type(const std::string& name) const override {
        if (name == "p_len" || name == "pitch" || name == "sid") return OnnxInput::Type::Int64;
        return OnnxInput::Type::Float;
    }
    std::vector<int64_t> input_shape(const std::string& name) const override {
        const auto g = derive_realtime_geometry(model_sr_);
        if (role_ == "front") {
            if (name == "feats") return {1, static_cast<int64_t>(g.front_frames), static_cast<int64_t>(emb_dim_)};
            if (name == "latent_noise") return {1, 192, static_cast<int64_t>(g.latent_frames)};
            if (name == "pitch") return {1, static_cast<int64_t>(g.front_frames)};
            return {1};
        }
        if (role_ == "decoder") {
            if (name == "z") return {1, 192, static_cast<int64_t>(g.return_frames)};
            if (name == "pitchf") return {1, static_cast<int64_t>(g.return_frames)};
            if (name == "source_phase") return {1, 1, 1};
            if (name == "source_noise") return {1, static_cast<int64_t>(g.return_frames * g.model_frame_out), 1};
            return {1};
        }
        // offline generator
        if (name == "feats") return {1, gen_frames_, static_cast<int64_t>(emb_dim_)};
        if (name == "latent_noise") return {1, 192, gen_frames_};
        if (name == "source_phase") return {1, 1, 1};
        if (name == "source_noise") return {1, gen_frames_ > 0 ? gen_frames_ * static_cast<int64_t>(model_sr_ / 100) : -1, 1};
        if (name == "pitch" || name == "pitchf") return {1, gen_frames_};
        return {1};
    }
    std::vector<int64_t> max_input_shape(const std::string& name) const override {
        if (role_ == "generator" && name == "feats") return {1, gen_max_, static_cast<int64_t>(emb_dim_)};
        return input_shape(name);
    }
    std::vector<float> run(const std::vector<const char*>&,
                           const std::vector<std::vector<int64_t>>&,
                           const std::vector<std::vector<float>>&,
                           const std::vector<const char*>&) override {
        return {};
    }
    std::vector<float> run(const std::vector<OnnxInput>& inputs,
                           const std::vector<const char*>&) override {
        const auto find_input = [&](const char* name) -> const OnnxInput& {
            for (const auto& inp : inputs) if (inp.name && std::string(inp.name) == name) return inp;
            throw std::runtime_error(std::string("missing input: ") + name);
        };
        if (role_ == "front") {
            rec_.front_calls.push_back(inputs);
            const auto g = derive_realtime_geometry(model_sr_);
            const auto& feats = find_input("feats");
            if (feats.shape != input_shape("feats")) throw std::runtime_error("bad front feats shape");
            // Return deterministic latent z of shape [1, 192, return_frames], modulated by feats mean
            std::vector<float> z(192 * g.return_frames, 0.0f);
            for (size_t t = 0; t < g.return_frames; ++t) {
                const size_t f_idx = g.skip_head + t;
                const float f_val = feats.floats[f_idx * emb_dim_];
                for (size_t c = 0; c < 192; ++c) z[c * g.return_frames + t] = f_val * 0.1f;
            }
            return z;
        }
        if (role_ == "decoder") {
            rec_.decoder_calls.push_back(inputs);
            const auto g = derive_realtime_geometry(model_sr_);
            const auto& pitchf = find_input("pitchf");
            const auto& z = find_input("z");
            if (z.shape != input_shape("z")) throw std::runtime_error("bad decoder z shape");
            if (pitchf.shape != input_shape("pitchf")) throw std::runtime_error("bad decoder pitchf shape");
            std::vector<float> audio(g.return_frames * g.model_frame_out, 0.0f);
            for (size_t t = 0; t < g.return_frames; ++t) {
                const float pf = pitchf.floats[t];
                for (size_t s = 0; s < g.model_frame_out; ++s) {
                    const size_t idx = t * g.model_frame_out + s;
                    const double tm = static_cast<double>(idx) / model_sr_;
                    audio[idx] = pf > 0.0f
                        ? static_cast<float>(0.2 * std::sin(2.0 * kPi * pf * tm))
                        : static_cast<float>(0.05 * std::sin(2.0 * kPi * 5200.0 * tm));
                }
            }
            return audio;
        }
        // generator
        rec_.generator_calls.push_back(inputs);
        const auto& pitchf = find_input("pitchf");
        const size_t T = static_cast<size_t>(pitchf.shape[1]);
        const size_t out_per_frame = model_sr_ / 100;
        std::vector<float> audio(T * out_per_frame, 0.0f);
        for (size_t t = 0; t < T; ++t) {
            const float pf = pitchf.floats[t];
            for (size_t s = 0; s < out_per_frame; ++s) {
                const size_t idx = t * out_per_frame + s;
                const double tm = static_cast<double>(idx) / model_sr_;
                audio[idx] = pf > 0.0f
                    ? static_cast<float>(0.2 * std::sin(2.0 * kPi * pf * tm))
                    : static_cast<float>(0.05 * std::sin(2.0 * kPi * 5200.0 * tm));
            }
        }
        return audio;
    }

private:
    std::string role_;
    uint32_t model_sr_;
    int64_t gen_frames_;
    int64_t gen_max_;
    uint32_t emb_dim_;
    RecordedCalls& rec_;
};

class CalibStubExtractor final : public FeatureExtractor {
public:
    CalibStubExtractor(std::vector<float> f0, std::vector<float> feats)
        : FeatureExtractor({}, std::nullopt, "cpu", false, false, false,
                           std::nullopt, std::nullopt, true)
        , f0_(std::move(f0)), feats_(std::move(feats)) {}

    std::vector<float> extract_f0(const std::vector<float>&, uint32_t, const std::string&) override {
        return f0_;
    }
    std::vector<float> extract_features(const std::vector<float>&, uint32_t) override {
        return feats_;
    }

private:
    std::vector<float> f0_;
    std::vector<float> feats_;
};

nlohmann::json parse_reply_json(const std::vector<uint8_t>& bytes) {
    return nlohmann::json::parse(bytes, nullptr, false);
}

CtlMessage make_msg(uint16_t type, const nlohmann::json& body) {
    CtlMessage m;
    m.type = type;
    m.request_id = 1;
    const std::string s = body.dump();
    m.body.assign(s.begin(), s.end());
    return m;
}

} // namespace

int main() {
    std::printf("test_strict_sculptor_json_validation\n");
    {
        TempDir dir("mozart-cal-sc");
        std::string reason;

        // Missing file
        CHECK(!SculptorParams::from_json_strict(dir.path / "sculptor.json", reason).has_value()
              && reason.rfind("sculptor.json missing", 0) == 0,
              "missing sculptor.json -> sculptor.json missing");

        // Directory instead of file
        std::filesystem::create_directories(dir.path / "sculptor_dir");
        CHECK(!SculptorParams::from_json_strict(dir.path / "sculptor_dir", reason).has_value()
              && reason.rfind("sculptor.json missing", 0) == 0,
              "directory sculptor.json -> sculptor.json missing");

        // Invalid JSON & non-object roots
        for (const char* bad : {"{bad", "[]", "123", "\"str\"", "null", "true"}) {
            CHECK(!SculptorParams::from_json_text_strict(bad, reason).has_value()
                  && reason.rfind("sculptor.json malformed:", 0) == 0,
                  (std::string("rejects ") + bad).c_str());
        }

        // Boolean coercion MUST be rejected
        for (const char* bool_case : {
                 R"({"gender":true,"target_f0":228.0,"target_f0_std":2.6,"softness":0.7})",
                 R"({"gender":false,"target_f0":228.0,"target_f0_std":2.6,"softness":0.7})",
                 R"({"gender":1,"target_f0":true,"target_f0_std":2.6,"softness":0.7})",
                 R"({"gender":1,"target_f0":228.0,"target_f0_std":false,"softness":0.7})",
                 R"({"gender":1,"target_f0":228.0,"target_f0_std":2.6,"softness":true})",
             }) {
            CHECK(!SculptorParams::from_json_text_strict(bool_case, reason).has_value()
                  && reason.rfind("sculptor.json malformed:", 0) == 0,
                  "rejects JSON boolean coercion in sculptor.json");
        }

        // Non-integer gender (even 1.0) & out-of-range fields
        for (const char* range_case : {
                 R"({"gender":1.0,"target_f0":228.0,"target_f0_std":2.6,"softness":0.7})",
                 R"({"gender":0,"target_f0":228.0,"target_f0_std":2.6,"softness":0.7})",
                 R"({"gender":2,"target_f0":228.0,"target_f0_std":2.6,"softness":0.7})",
                 R"({"gender":1,"target_f0":0.0,"target_f0_std":2.6,"softness":0.7})",
                 R"({"gender":1,"target_f0":-10.0,"target_f0_std":2.6,"softness":0.7})",
                 R"({"gender":1,"target_f0":228.0,"target_f0_std":-0.1,"softness":0.7})",
                 R"({"gender":1,"target_f0":228.0,"target_f0_std":2.6,"softness":-0.1})",
                 R"({"gender":1,"target_f0":228.0,"target_f0_std":2.6,"softness":1.1})",
                 R"({"gender":-1,"target_f0":"228","target_f0_std":2.6,"softness":0.7})",
             }) {
            CHECK(!SculptorParams::from_json_text_strict(range_case, reason).has_value()
                  && reason.rfind("sculptor.json malformed:", 0) == 0,
                  "rejects non-integer / out-of-range sculptor.json field");
        }

        // Valid JSON with extra metadata keys
        const auto valid = SculptorParams::from_json_text_strict(
            R"({"gender":-1,"target_f0":125.5,"target_f0_std":0.0,"softness":0.0,"note":"extra"})",
            reason);
        CHECK(valid.has_value() && valid->gender == -1
              && std::fabs(valid->target_f0 - 125.5f) < 1e-4f
              && valid->target_f0_std == 0.0f && valid->softness == 0.0f,
              "accepts valid sculptor.json with extra metadata keys");
    }

    std::printf("test_capture_dry_frames_raii\n");
    {
        TempDir dir("mozart-cal-sock");
        const auto in_sock_to = dir.path / "rvc-in-timeout.sock";
        const auto in_sock = dir.path / "rvc-in.sock";
        const auto out_sock = dir.path / "rvc-out.sock";
        std::vector<float> pcm_out;
        std::string reason;

        // Empty path rejected
        CHECK(!capture_dry_frames({}, 250, 100, 8, pcm_out, reason)
              && !reason.empty(),
              "empty input_socket is rejected");

        // Timeout (< 250 frames) closes fd immediately and does not touch rvc-out.sock
        {
            std::thread sender([&] {
                for (int i = 0; i < 40; ++i) {
                    if (std::filesystem::exists(in_sock_to)) break;
                    std::this_thread::sleep_for(std::chrono::milliseconds(5));
                }
                if (std::filesystem::exists(in_sock_to)) {
                    std::vector<float> tone(320, 0.25f);
                    send_input_frames(in_sock_to, tone, 5);
                }
            });
            const bool ok = capture_dry_frames(in_sock_to, 250, 150, 8, pcm_out, reason);
            sender.join();
            CHECK(!ok && reason.find("insufficient dry audio frames captured") != std::string::npos
                  && !std::filesystem::exists(out_sock),
                  "capture_dry_frames timeout returns insufficient frames and leaves out_sock untouched");
        }

        // 250 valid frames + malformed packet filtering + immediate fd close
        {
            std::vector<float> tone(250 * MOZART_INPUT_SAMPLES);
            for (size_t i = 0; i < tone.size(); ++i) tone[i] = 0.1f * std::sin(0.05f * i);

            std::thread sender([&] {
                for (int i = 0; i < 40; ++i) {
                    if (std::filesystem::exists(in_sock)) break;
                    std::this_thread::sleep_for(std::chrono::milliseconds(5));
                }
                // Send malformed short & bad-magic packets first
                const uint8_t bad_short[4] = {1, 2, 3, 4};
                send_dgram_packet(in_sock, bad_short, sizeof(bad_short));
                std::vector<uint8_t> bad_magic(kInputPacketBytes, 0xAB);
                send_dgram_packet(in_sock, bad_magic.data(), bad_magic.size());
                send_input_frames(in_sock, tone, 250);
            });
            const bool ok = capture_dry_frames(in_sock, 250, 2000, 8, pcm_out, reason);
            sender.join();
            CHECK(ok && pcm_out.size() == 250 * MOZART_INPUT_SAMPLES
                  && std::fabs(pcm_out[17] - tone[17]) < 1e-6f
                  && std::fabs(pcm_out.back() - tone.back()) < 1e-6f
                  && !std::filesystem::exists(out_sock),
                  "capture_dry_frames captures 250 valid frames ignoring malformed packets");
        }
    }

    std::printf("test_gates_1_to_8_and_21_scenarios\n");
    {
        TempDir idx_dir("mozart-cal-sim");
        const SculptorParams sc_f{1, 240.0f, 22.0f, 0.4f};
        const SculptorParams sc_m{-1, 115.0f, 14.0f, 0.3f};
        const SculptorParams sc_match{1, 228.0f, 20.0f, 0.5f};
        const SculptorParams sc_sp_f{1, 228.0f, 22.0f, 0.4f};
        const SculptorParams sc_sp_m{-1, 120.0f, 15.0f, 0.3f};

        const auto s1_audio = synth_singing_or_speech(130.0, 5.0, 35.0,
            {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
            {{0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
            0.0015, 0.28, false, 1);
        const auto s1_idx = build_synthetic_ivf_index(idx_dir.path / "s1.index", s1_audio, 0.60, 11);

        RvcCalibrateOutput out;
        std::string reason;

        // Gate 1 edge cases: non-finite, duration < 1s, duration > 10s
        {
            auto nan_audio = s1_audio;
            nan_audio[100] = std::numeric_limits<float>::quiet_NaN();
            CHECK(run_calibration(nan_audio.data(), nan_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                  make_sim_ops(s1_audio), out, reason) == CalibrateStatus::InvalidArgument,
                  "Gate 1 rejects non-finite sample");
            std::vector<float> short_audio(320 * 10, 0.1f); // 0.2s
            CHECK(run_calibration(short_audio.data(), short_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                  make_sim_ops(short_audio), out, reason) == CalibrateStatus::InvalidArgument,
                  "Gate 1 rejects duration < 1.0 s");
            std::vector<float> long_audio(320 * 501, 0.1f); // 10.02s
            CHECK(run_calibration(long_audio.data(), long_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                  make_sim_ops(long_audio), out, reason) == CalibrateStatus::InvalidArgument,
                  "Gate 1 rejects duration > 10.0 s");
        }

        // Gate 6 priority (low SNR crushes F0 -> "low SNR" even when voiced_frames < 50)
        {
            std::mt19937_64 rng6(606);
            std::normal_distribution<double> normal(0.0, 1.0);
            std::vector<float> noisy(80000);
            for (float& s : noisy) s = static_cast<float>(normal(rng6) * 0.08);
            const auto st = run_calibration(noisy.data(), noisy.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(noisy), out, reason);
            CHECK(st == CalibrateStatus::InvalidArgument && reason.find("low SNR") != std::string::npos,
                  "Gate 6 reports low SNR before Gate 7 when loud noise crushes F0");
        }

        // S1: Male singing -> Female target
        {
            const auto st = run_calibration(s1_audio.data(), s1_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s1_audio, 0.0, 0.30, sc_f.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok && out.pitch_shift >= 10 && out.pitch_shift <= 12
                  && out.index_rate > 0.0 && out.diagnostics.has_index,
                  "S1 Male singing -> Female target passes");
        }

        // S2: Female singing -> Male target
        {
            const auto s2_audio = synth_singing_or_speech(245.0, 5.0, 30.0,
                {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
                {{0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
                0.0015, 0.28, false, 2);
            const auto s2_idx = build_synthetic_ivf_index(idx_dir.path / "s2.index", s2_audio, 0.60, 12);
            const auto st = run_calibration(s2_audio.data(), s2_audio.size(), sc_m, s2_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s2_audio, 0.0, 0.30, sc_m.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok && out.pitch_shift >= -12 && out.pitch_shift <= -10
                  && out.index_rate > 0.0,
                  "S2 Female singing -> Male target passes");
        }

        // S3: Matched-register wide-dynamics singing
        {
            const auto s3_audio = synth_singing_or_speech(225.0, 5.0, 25.0,
                {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
                {{0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
                0.0015, 0.28, true, 3);
            const auto s3_idx = build_synthetic_ivf_index(idx_dir.path / "s3.index", s3_audio, 0.22, 13);
            const auto st = run_calibration(s3_audio.data(), s3_audio.size(), sc_match, s3_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s3_audio, 0.0, 0.30, sc_match.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok && out.pitch_shift >= -1 && out.pitch_shift <= 1
                  && out.index_rate >= 0.50 && out.rms_mix_rate <= 0.25,
                  "S3 Matched-register wide-dynamics singing passes");
        }

        // S4: Dry male speech -> Female target
        {
            const auto s4_audio = synth_singing_or_speech(142.0, 5.0, 12.0,
                {{0.12, 0.90}, {1.05, 1.85}, {2.05, 2.82}},
                {{0.05, 0.12}, {0.90, 1.00}, {1.85, 1.98}},
                0.0015, 0.28, false, 4);
            const auto s4_idx = build_synthetic_ivf_index(idx_dir.path / "s4.index", s4_audio, 0.50, 14);
            const auto st = run_calibration(s4_audio.data(), s4_audio.size(), sc_sp_f, s4_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s4_audio, 0.0, 0.30, sc_sp_f.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok && out.diagnostics.user_median_f0_hz >= 110.0
                  && out.diagnostics.user_median_f0_hz <= 190.0 && out.diagnostics.snr_db >= 10.0
                  && out.pitch_shift > 0,
                  "S4 Dry male speech -> Female target passes");
        }

        // S5: Dry female speech -> Male target
        {
            const auto s5_audio = synth_singing_or_speech(220.0, 5.0, 15.0,
                {{0.12, 0.95}, {1.15, 2.05}, {2.20, 2.85}},
                {{0.04, 0.12}, {0.95, 1.08}, {2.05, 2.16}},
                0.0015, 0.28, false, 5);
            const auto s5_idx = build_synthetic_ivf_index(idx_dir.path / "s5.index", s5_audio, 0.50, 15);
            const auto st = run_calibration(s5_audio.data(), s5_audio.size(), sc_sp_m, s5_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s5_audio, 0.0, 0.30, sc_sp_m.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok && out.pitch_shift < 0 && out.diagnostics.snr_db >= 10.0,
                  "S5 Dry female speech -> Male target passes");
        }

        // S6: No-.index fallback -> index_rate == 0.0, protect == 0.33, has_index == false
        {
            const auto st = run_calibration(s1_audio.data(), s1_audio.size(), sc_f, nullptr, kSr16k, kEmbDim,
                                            make_sim_ops(s1_audio, 0.0, 0.30, sc_f.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok && !out.diagnostics.has_index
                  && out.index_rate == 0.0 && std::fabs(out.protect - 0.33) < 1e-9
                  && out.pitch_shift >= 10 && out.pitch_shift <= 12,
                  "S6 No-.index fallback sets index_rate=0.0, protect=0.33");
        }

        // S9: Insufficient voiced frames (< 0.50 s)
        {
            const auto s9_audio = synth_singing_or_speech(180.0, 5.0, 35.0,
                {{1.00, 1.25}}, {{0.50, 0.70}, {1.40, 1.60}},
                0.0015, 0.28, false, 9);
            const auto st = run_calibration(s9_audio.data(), s9_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s9_audio), out, reason);
            CHECK(st == CalibrateStatus::InvalidArgument
                  && reason.find("insufficient voiced speech") != std::string::npos,
                  "S9 Insufficient voiced frames rejected as InvalidArgument");
        }

        // S10: Low SNR noisy input
        const auto s10_audio = synth_singing_or_speech(150.0, 5.0, 35.0,
            {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
            {{0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
            0.055, 0.28, false, 10);
        {
            const auto st = run_calibration(s10_audio.data(), s10_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s10_audio), out, reason);
            CHECK(st == CalibrateStatus::InvalidArgument && reason.find("low SNR") != std::string::npos,
                  "S10 Low SNR rejected as InvalidArgument");
        }

        // S11a & S11b: Pure silence & Clipping
        {
            std::mt19937_64 rng11(110);
            std::normal_distribution<double> normal(0.0, 1.0);
            std::vector<float> s11a(80000);
            for (float& s : s11a) s = static_cast<float>(normal(rng11) * 0.0004);
            CHECK(run_calibration(s11a.data(), s11a.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                  make_sim_ops(s11a), out, reason) == CalibrateStatus::InvalidArgument
                  && reason.find("silent or too quiet") != std::string::npos,
                  "S11a Pure silence rejected");

            std::vector<float> s11b = s1_audio;
            for (float& s : s11b) s = std::clamp(s * 8.0f, -1.0f, 1.0f);
            CHECK(run_calibration(s11b.data(), s11b.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                  make_sim_ops(s11b), out, reason) == CalibrateStatus::InvalidArgument
                  && reason.find("clipping") != std::string::npos,
                  "S11b Clipping rejected");
        }

        // S12a & S12b: High-sibilance protect <= 0.15 & noisy-dynamics rms_mix_rate > 0
        {
            const auto s12a_audio = synth_singing_or_speech(145.0, 5.0, 35.0,
                {{0.25, 1.25}, {1.70, 2.70}},
                {{0.05, 0.25}, {1.25, 1.65}, {2.70, 2.95}},
                0.0015, 0.30, false, 121);
            const auto s12a_idx = build_synthetic_ivf_index(idx_dir.path / "s12a.index", s12a_audio, 0.72, 122);
            const auto st12a = run_calibration(s12a_audio.data(), s12a_audio.size(), sc_f, s12a_idx.get(), kSr16k, kEmbDim,
                                               make_sim_ops(s12a_audio, 0.0, 0.30, sc_f.target_f0), out, reason);
            CHECK(st12a == CalibrateStatus::Ok && out.protect <= 0.15,
                  "S12a High-sibilance selects protect <= 0.15 (realtime polarity)");

            const auto s12b_audio = synth_singing_or_speech(180.0, 5.0, 35.0,
                {{0.25, 0.95}, {1.75, 2.55}},
                {{1.05, 1.25}},
                0.012, 0.65, true, 123);
            const auto s12b_idx = build_synthetic_ivf_index(idx_dir.path / "s12b.index", s12b_audio, 0.45, 124);
            const auto st12b = run_calibration(s12b_audio.data(), s12b_audio.size(), sc_f, s12b_idx.get(), kSr16k, kEmbDim,
                                               make_sim_ops(s12b_audio, -6.0, 0.45, sc_f.target_f0), out, reason);
            CHECK(st12b == CalibrateStatus::Ok && out.rms_mix_rate > 0.0,
                  "S12b Noisy-dynamics selects rms_mix_rate > 0.0");
        }

        // S13: Frame-misaligned input (80100 % 320 != 0)
        {
            std::vector<float> s13_audio = s1_audio;
            s13_audio.insert(s13_audio.end(), s1_audio.begin(), s1_audio.begin() + 100);
            const auto st = run_calibration(s13_audio.data(), s13_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s13_audio), out, reason);
            CHECK(st == CalibrateStatus::InvalidArgument && reason.find("320") != std::string::npos,
                  "S13 Misaligned 80100 samples rejected");
        }

        // S15: 4% digital-silence dropout does not mask low SNR
        {
            auto s15_audio = s10_audio;
            const size_t drop = static_cast<size_t>(std::llround(s15_audio.size() * 0.04));
            std::fill_n(s15_audio.begin(), drop, 0.0f);
            const auto st = run_calibration(s15_audio.data(), s15_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s15_audio), out, reason);
            CHECK(st == CalibrateStatus::InvalidArgument && reason.find("low SNR") != std::string::npos,
                  "S15 4% digital-silence dropout still catches low SNR");
        }

        // S16: Steady -35 dBFS noise activates G_quiet and forces rms_mix_rate > 0
        {
            const auto s16_audio = synth_singing_or_speech(150.0, 5.0, 35.0,
                {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
                {{0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
                std::pow(10.0, -35.0 / 20.0), 0.18, false, 42);
            const auto s16_idx = build_synthetic_ivf_index(idx_dir.path / "s16.index", s16_audio, 0.50, 43);
            const auto st = run_calibration(s16_audio.data(), s16_audio.size(), sc_f, s16_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s16_audio, 0.0, 0.30, sc_f.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok && out.diagnostics.noise_floor_dbfs > -36.5
                  && out.diagnostics.snr_db >= 10.0 && out.rms_mix_rate > 0.0,
                  "S16 Steady -35 dBFS noise selects rms_mix_rate > 0");
        }

        // S17a & S17b: Continuous >90% voiced clean vs loud-noise
        const auto s17a_clean = synth_singing_or_speech(150.0, 5.0, 35.0,
            {{0.0, 5.0}}, {}, 0.0015, 0.14, false, 171);
        {
            const auto st = run_calibration(s17a_clean.data(), s17a_clean.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s17a_clean, 0.0, 0.30, sc_f.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok, "S17a Continuous >90% clean singing accepted");
        }
        {
            const auto s17b_noisy = synth_singing_or_speech(150.0, 5.0, 35.0,
                {{0.0, 5.0}}, {}, 0.042, 0.20, false, 172);
            const auto st = run_calibration(s17b_noisy.data(), s17b_noisy.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s17b_noisy), out, reason);
            CHECK(st == CalibrateStatus::InvalidArgument && reason.find("low SNR") != std::string::npos,
                  "S17b Continuous >90% voiced + loud noise rejected");
        }

        // S18: 5% 1-LSB (-90.3 dBFS) dithered dropout on S10 does not collapse noise floor
        {
            std::mt19937_64 rng18(180);
            auto s18_audio = s10_audio;
            const size_t drop = static_cast<size_t>(std::llround(s18_audio.size() * 0.05));
            for (size_t i = 0; i < drop; ++i) {
                s18_audio[i] = ((rng18() & 1ULL) ? 1.0f : -1.0f) / 32768.0f;
            }
            const auto st = run_calibration(s18_audio.data(), s18_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s18_audio), out, reason);
            CHECK(st == CalibrateStatus::InvalidArgument && reason.find("low SNR") != std::string::npos,
                  "S18 1-LSB dithered dropout cliff guard catches low SNR");
        }

        // S19: Steady -24 dBFS noise (no <0.05 cap in G_quiet) selects rms_mix_rate > 0
        {
            const auto s19_audio = synth_singing_or_speech(150.0, 5.0, 35.0,
                {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
                {{0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
                0.063, 0.50, false, 42);
            const auto s19_idx = build_synthetic_ivf_index(idx_dir.path / "s19.index", s19_audio, 0.50, 19);
            const auto st = run_calibration(s19_audio.data(), s19_audio.size(), sc_f, s19_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s19_audio, 0.0, 0.30, sc_f.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok && out.diagnostics.noise_floor_dbfs > -26.0
                  && out.diagnostics.snr_db >= 10.0 && out.rms_mix_rate > 0.0,
                  "S19 Steady -24 dBFS noise adaptive G_quiet (no <0.05 cap) selects rms_mix_rate > 0");
        }

        // S20: 24-bit soft whisper over -105 dBFS pause floor
        {
            const auto s20_audio = synth_singing_or_speech(150.0, 5.0, 35.0,
                {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
                {{0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
                std::pow(10.0, -105.0 / 20.0), 0.015, false, 20);
            const auto s20_idx = build_synthetic_ivf_index(idx_dir.path / "s20.index", s20_audio, 0.50, 21);
            const auto st = run_calibration(s20_audio.data(), s20_audio.size(), sc_f, s20_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s20_audio, 0.0, 0.30, sc_f.target_f0), out, reason);
            CHECK(st == CalibrateStatus::Ok && out.diagnostics.noise_floor_dbfs <= -100.0
                  && out.diagnostics.snr_db >= 10.0,
                  "S20 24-bit soft whisper preserves -105 dBFS pause floor");
        }

        // S21: 10 Hz subsonic rumble (-20.1 dBFS) on continuous speech rejected
        {
            auto s21_audio = s17a_clean;
            const double amp21 = std::pow(10.0, -20.1 / 20.0) * std::sqrt(2.0);
            for (size_t i = 0; i < s21_audio.size(); ++i) {
                const double r = amp21 * std::sin(2.0 * kPi * 10.0 * static_cast<double>(i) / kSr16k);
                s21_audio[i] = static_cast<float>(std::clamp(static_cast<double>(s21_audio[i]) + r, -0.9999, 0.9999));
            }
            const auto st = run_calibration(s21_audio.data(), s21_audio.size(), sc_f, s1_idx.get(), kSr16k, kEmbDim,
                                            make_sim_ops(s21_audio), out, reason);
            CHECK(st == CalibrateStatus::InvalidArgument && reason.find("low SNR") != std::string::npos,
                  "S21 10 Hz subsonic rumble rejected as low SNR");
        }
    }

    std::printf("test_polarity_and_pre_limit_pclip\n");
    {
        // Verify apply_realtime_protect polarity directly: p=0.0 -> 100% unindexed, p=0.5 -> 0% unindexed
        std::vector<float> feats_idx = {10.0f, 10.0f, 20.0f, 20.0f};
        const std::vector<float> unidx = {1.0f, 1.0f};
        const std::vector<float> pitchf = {0.0f, 150.0f};
        std::vector<float> f0_p0 = feats_idx;
        RVCInferencer::apply_realtime_protect(f0_p0, unidx, pitchf, 0, 0, 1, 2, 0.0f);
        CHECK(std::fabs(f0_p0[0] - 1.0f) < 1e-6f && std::fabs(f0_p0[2] - 20.0f) < 1e-6f,
              "protect=0.0 preserves 100% unindexed features on unvoiced frames");
        std::vector<float> f0_p05 = feats_idx;
        RVCInferencer::apply_realtime_protect(f0_p05, std::vector<float>{}, pitchf, 0, 0, 1, 2, 0.5f);
        CHECK(std::fabs(f0_p05[0] - 10.0f) < 1e-6f,
              "protect=0.5 keeps 100% indexed features");

        // Verify Step 4 measures P_clip BEFORE limit_peak(0.99f):
        // Create clean speech with high-amplitude transient and quiet pause; vocoder has -20 dB gain
        // so rms_mix_rate=0.0 boosts gain up to 4x, overflowing > 1.0 on loud peaks before limit_peak.
        const auto audio = synth_singing_or_speech(150.0, 5.0, 35.0,
            {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
            {{0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
            0.001, 0.85, true, 99);
        const SculptorParams sc{1, 228.0f, 20.0f, 0.5f};
        CalibrationEngineOps ops;
        const auto fe = compute_frame_rms_db(audio);
        ops.extract_f0_100hz = [&fe](const std::vector<float>& hpf) { return sim_extract_f0_100hz(hpf, fe); };
        ops.extract_features_50hz = [](const std::vector<float>&) { return std::vector<float>(250 * 4, 0.5f); };
        // Vocoder emits constant 0.35 amplitude on voiced frames -> at m=0.0, gain = min((0.6/0.35), 4.0) ~ 1.7
        // wait: if vocoder emits 0.65 and input is 0.85? Better: vocoder emits 0.30, input is 0.90 -> gain=3.0,
        // wait: if vocoder emits 0.35 and input peak is 0.92, rms is 0.65 -> gain=1.86 -> 0.35*1.86=0.65 < 0.99.
        // To trigger P_clip > 0 before limit_peak: make vocoder output have high crest factor (spikes of 0.85 with RMS 0.25),
        // while input RMS is 0.55 -> gain = (0.55/0.25)^(1-m) = 2.2^(1-m). At m=0.0, spike 0.85*2.2 = 1.87 >= 0.989!
        // At m=1.0, spike is 0.85 < 0.989 (P_clip == 0).
        ops.synthesize = [&](const std::vector<float>&, const std::vector<float>& pitchf, const std::vector<int64_t>&) {
            std::vector<float> y(pitchf.size() * 160, 0.0f);
            for (size_t t = 0; t < pitchf.size(); ++t) {
                for (size_t s = 0; s < 160; ++s) {
                    if (pitchf[t] > 0.0f) {
                        y[t * 160 + s] = (s % 16 == 0) ? 0.85f : 0.15f;
                    } else {
                        y[t * 160 + s] = 0.001f;
                    }
                }
            }
            return y;
        };
        RvcCalibrateOutput out;
        std::string reason;
        const auto st = run_calibration(audio.data(), audio.size(), sc, nullptr, kSr16k, 4, ops, out, reason);
        CHECK(st == CalibrateStatus::Ok && out.rms_mix_rate > 0.0,
              "pre-limit P_clip penalizes clipping before limit_peak(0.99f)");
    }

    std::printf("test_stream_session_inference_backend_e2e\n");
    {
        const auto dry_audio = synth_singing_or_speech(140.0, 5.0, 25.0,
            {{0.35, 1.55}, {2.05, 3.25}, {3.65, 4.65}},
            {{0.24, 0.34}, {1.56, 1.66}, {1.94, 2.04}, {3.26, 3.36}, {3.54, 3.64}, {4.66, 4.76}},
            0.0015, 0.30, false, 77);
        const auto fe = compute_frame_rms_db(dry_audio);
        const auto hpf = RVCInferencer::highpass_48hz(dry_audio);
        const auto f0_vec = sim_extract_f0_100hz(hpf, fe);
        // Feature vector: 249 frames x 8 dims (realistic HuBERT length on 80000 samples)
        constexpr uint32_t kTestDim = 8;
        std::vector<float> feat_vec(249 * kTestDim, 0.2f);
        for (size_t k = 0; k < 249; ++k) {
            for (size_t c = 0; c < kTestDim; ++c) {
                feat_vec[k * kTestDim + c] = 0.2f + 0.01f * static_cast<float>((k + c) % 7);
            }
        }

        // Test 1: sculptor.json missing / boolean malformed -> NotReady fast-fail BEFORE touching rvc-in.sock
        // (even without sculptor.onnx / sculptor.engine, never falls back to 228.0f!)
        {
            TempDir dir("mozart-cal-e2e-sc");
            const auto model_dir = dir.path / "models" / "m1";
            std::filesystem::create_directories(model_dir);
            std::ofstream(model_dir / "config.json")
                << R"({"data":{"sampling_rate":48000},"model":{"emb_channels":8}})";
            std::ofstream(model_dir / "m1.onnx");

            RecordedCalls rec;
            InferenceBackendConfig cfg;
            cfg.models_dir = dir.path / "models";
            cfg.input_socket = dir.path / "rvc-in.sock";
            cfg.output_socket = dir.path / "rvc-out.sock";
            cfg.feature_extractor = std::make_shared<CalibStubExtractor>(f0_vec, feat_vec);
            cfg.engine_factory = [&](const std::filesystem::path&) {
                return std::make_unique<CalibStubEngine>("generator", 48000, -1, -1, kTestDim, rec);
            };
            StreamSession session(std::make_unique<InferenceBackend>(cfg));
            const auto load_r = parse_reply_json(session.handle(make_msg(
                MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "m1"}})));
            CHECK(load_r.at("status") == "ok", "e2e model loaded without sculptor.onnx");

            // Missing sculptor.json -> instant NotReady without binding rvc-in.sock
            const auto t0 = std::chrono::steady_clock::now();
            const auto miss_r = parse_reply_json(session.handle(make_msg(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            const auto ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                std::chrono::steady_clock::now() - t0).count();
            CHECK(miss_r.at("code") == MOZART_CTL_CODE_NOT_READY
                  && miss_r.at("data").is_null()
                  && miss_r.at("reason").get<std::string>().rfind("sculptor.json missing", 0) == 0
                  && ms < 500 && !std::filesystem::exists(cfg.input_socket),
                  "S7 missing sculptor.json fails fast as NotReady without touching rvc-in.sock");

            // Boolean sculptor.json -> instant NotReady without 228.0f fallback
            std::ofstream(model_dir / "sculptor.json")
                << R"({"gender":1,"target_f0":true,"target_f0_std":2.6,"softness":0.7})";
            const auto bool_r = parse_reply_json(session.handle(make_msg(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            CHECK(bool_r.at("code") == MOZART_CTL_CODE_NOT_READY
                  && bool_r.at("data").is_null()
                  && bool_r.at("reason").get<std::string>().rfind("sculptor.json malformed:", 0) == 0
                  && !std::filesystem::exists(cfg.input_socket),
                  "S14 boolean sculptor.json fails fast as NotReady without touching rvc-in.sock");
        }

        // Test 2: Realtime front+decoder across 32000 / 40000 / 48000 Hz + .index + rvc-in.sock
        for (uint32_t sr : {32000u, 40000u, 48000u}) {
            TempDir dir("mozart-cal-rt");
            const auto model_dir = dir.path / "models" / "rtm";
            std::filesystem::create_directories(model_dir);
            std::ofstream(model_dir / "config.json")
                << "{\"data\":{\"sampling_rate\":" << sr << "},\"model\":{\"emb_channels\":8}}";
            std::ofstream(model_dir / "rtm-front.onnx");
            std::ofstream(model_dir / "rtm-decoder.onnx");
            std::ofstream(model_dir / "sculptor.json")
                << R"({"gender":1,"target_f0":228.0,"target_f0_std":2.6,"softness":0.7})";

            // Write matching kTestDim binary IwFl index
            std::vector<float> centroids(4 * kTestDim, 0.5f);
            std::vector<float> codes(4 * 8 * kTestDim, 0.55f);
            write_faiss_ivf_index(model_dir / "rtm.index", kTestDim, centroids, 4, codes, 8);

            RecordedCalls rec;
            InferenceBackendConfig cfg;
            cfg.models_dir = dir.path / "models";
            cfg.input_socket = dir.path / "rvc-in.sock";
            cfg.output_socket = dir.path / "rvc-out.sock";
            cfg.feature_extractor = std::make_shared<CalibStubExtractor>(f0_vec, feat_vec);
            cfg.engine_factory = [&](const std::filesystem::path& p) {
                const auto stem = p.stem().string();
                const std::string role = (stem.find("-front") != std::string::npos) ? "front" : "decoder";
                return std::make_unique<CalibStubEngine>(role, sr, -1, -1, kTestDim, rec);
            };
            StreamSession session(std::make_unique<InferenceBackend>(cfg));
            CHECK(parse_reply_json(session.handle(make_msg(
                      MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "rtm"}}))).at("status") == "ok",
                  ("load realtime model sr=" + std::to_string(sr)).c_str());

            std::thread sender([&] {
                for (int i = 0; i < 60; ++i) {
                    if (std::filesystem::exists(cfg.input_socket)) break;
                    std::this_thread::sleep_for(std::chrono::milliseconds(5));
                }
                send_input_frames(cfg.input_socket, dry_audio, kCalibrateTargetFrames);
            });
            const auto cal_r = parse_reply_json(session.handle(make_msg(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            sender.join();

            CHECK(cal_r.at("status") == "ok" && cal_r.at("code") == MOZART_CTL_CODE_OK
                  && cal_r.at("data").at("diagnostics").size() == 8
                  && cal_r.at("data").at("diagnostics").at("has_index") == true
                  && !rec.front_calls.empty() && !rec.decoder_calls.empty()
                  && !std::filesystem::exists(cfg.output_socket),
                  ("e2e realtime calibrate succeeds and leaves rvc-out.sock untouched sr=" + std::to_string(sr)).c_str());
        }

        // Test 3: Offline generator paths (dynamic, static >= 500, static < 500 split)
        for (const int64_t gen_frames : {int64_t{-1}, int64_t{520}, int64_t{200}}) {
            TempDir dir("mozart-cal-off");
            const auto model_dir = dir.path / "models" / "offm";
            std::filesystem::create_directories(model_dir);
            std::ofstream(model_dir / "config.json")
                << R"({"data":{"sampling_rate":40000},"model":{"emb_channels":8}})";
            std::ofstream(model_dir / "offm.onnx");
            std::ofstream(model_dir / "sculptor.json")
                << R"({"gender":-1,"target_f0":115.0,"target_f0_std":2.0,"softness":0.4})";

            RecordedCalls rec;
            InferenceBackendConfig cfg;
            cfg.models_dir = dir.path / "models";
            cfg.input_socket = dir.path / "rvc-in.sock";
            cfg.output_socket = dir.path / "rvc-out.sock";
            cfg.feature_extractor = std::make_shared<CalibStubExtractor>(f0_vec, feat_vec);
            cfg.engine_factory = [&](const std::filesystem::path&) {
                return std::make_unique<CalibStubEngine>("generator", 40000, gen_frames, gen_frames, kTestDim, rec);
            };
            StreamSession session(std::make_unique<InferenceBackend>(cfg));
            CHECK(parse_reply_json(session.handle(make_msg(
                      MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "offm"}}))).at("status") == "ok",
                  ("load offline generator frames=" + std::to_string(gen_frames)).c_str());

            std::thread sender([&] {
                for (int i = 0; i < 60; ++i) {
                    if (std::filesystem::exists(cfg.input_socket)) break;
                    std::this_thread::sleep_for(std::chrono::milliseconds(5));
                }
                send_input_frames(cfg.input_socket, dry_audio, kCalibrateTargetFrames);
            });
            const auto cal_r = parse_reply_json(session.handle(make_msg(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            sender.join();
            CHECK(cal_r.at("status") == "ok"
                  && cal_r.at("data").at("index_rate") == 0.0
                  && std::fabs(cal_r.at("data").at("protect").get<double>() - 0.33) < 1e-9
                  && cal_r.at("data").at("diagnostics").at("has_index") == false
                  && !rec.generator_calls.empty()
                  && (gen_frames == 200 ? rec.generator_calls.size() >= 3 : rec.generator_calls.size() == 1),
                  ("e2e offline generator calibrate succeeds frames=" + std::to_string(gen_frames)).c_str());
        }

        // Test 4: Production 6,000 ms timeout returns NotReady with data: null
        {
            TempDir dir("mozart-cal-to");
            const auto model_dir = dir.path / "models" / "tom";
            std::filesystem::create_directories(model_dir);
            std::ofstream(model_dir / "config.json")
                << R"({"data":{"sampling_rate":48000},"model":{"emb_channels":8}})";
            std::ofstream(model_dir / "tom.onnx");
            std::ofstream(model_dir / "sculptor.json")
                << R"({"gender":1,"target_f0":228.0,"target_f0_std":2.6,"softness":0.7})";

            RecordedCalls rec;
            InferenceBackendConfig cfg;
            cfg.models_dir = dir.path / "models";
            cfg.input_socket = dir.path / "rvc-in.sock";
            cfg.output_socket = dir.path / "rvc-out.sock";
            cfg.feature_extractor = std::make_shared<CalibStubExtractor>(f0_vec, feat_vec);
            cfg.engine_factory = [&](const std::filesystem::path&) {
                return std::make_unique<CalibStubEngine>("generator", 48000, -1, -1, kTestDim, rec);
            };
            StreamSession session(std::make_unique<InferenceBackend>(cfg));
            session.handle(make_msg(MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "tom"}}));

            std::thread sender([&] {
                for (int i = 0; i < 60; ++i) {
                    if (std::filesystem::exists(cfg.input_socket)) break;
                    std::this_thread::sleep_for(std::chrono::milliseconds(5));
                }
                send_input_frames(cfg.input_socket, dry_audio, 10);
            });
            const auto cal_r = parse_reply_json(session.handle(make_msg(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            sender.join();
            CHECK(cal_r.at("status") == "error"
                  && cal_r.at("code") == MOZART_CTL_CODE_NOT_READY
                  && cal_r.at("data").is_null()
                  && cal_r.at("reason").get<std::string>().find("10/250") != std::string::npos
                  && !std::filesystem::exists(cfg.output_socket),
                  "e2e 6000 ms timeout returns NotReady with 10/250 diagnostics and data=null");
        }
    }

    if (g_fail) {
        std::printf("\n%d test(s) FAILED\n", g_fail);
        return 1;
    }
    std::printf("\nall calibration tests passed\n");
    return 0;
}
