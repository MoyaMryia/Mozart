#include "rvc/calibrate.hpp"

#include <algorithm>
#include <array>
#include <cmath>
#include <cstdio>
#include <exception>
#include <limits>
#include <numeric>
#include <utility>
#include <vector>

#include "mozart/frame.h"
#include "rvc/feature_extractor.hpp"
#include "rvc/inferencer.hpp"

namespace rvc {

namespace {

constexpr uint32_t kSampleRate = 16000;
constexpr size_t kHop16k = 160;
constexpr size_t kInputFrameSamples = MOZART_INPUT_SAMPLES;
constexpr float kF0Min = 50.0f;
constexpr float kF0Max = 1100.0f;
constexpr float kOutputPeak = 0.99f;
constexpr double kPi = 3.14159265358979323846;

constexpr std::array<double, 5> kIndexRateGrid = {0.0, 0.25, 0.50, 0.75, 1.0};
constexpr std::array<double, 4> kProtectGrid = {0.0, 0.15, 0.33, 0.50};
constexpr std::array<double, 5> kRmsMixGrid = {0.0, 0.25, 0.50, 0.75, 1.0};

template <typename... Args>
std::string format_reason(const char* fmt, Args... args) {
    char buf[512];
    std::snprintf(buf, sizeof(buf), fmt, args...);
    return std::string(buf);
}

double linear_percentile(std::vector<double> vals, double q) {
    if (vals.empty()) return 0.0;
    std::sort(vals.begin(), vals.end());
    if (vals.size() == 1) return vals.front();
    const double pos = (q / 100.0) * static_cast<double>(vals.size() - 1);
    const size_t lo = static_cast<size_t>(std::floor(pos));
    const size_t hi = std::min(lo + 1, vals.size() - 1);
    const double frac = pos - static_cast<double>(lo);
    return vals[lo] * (1.0 - frac) + vals[hi] * frac;
}

void fft_radix2_double(std::vector<double>& re, std::vector<double>& im) {
    const size_t n = re.size();
    for (size_t i = 1, j = 0; i < n; ++i) {
        size_t bit = n >> 1;
        for (; j & bit; bit >>= 1) j ^= bit;
        j ^= bit;
        if (i < j) {
            std::swap(re[i], re[j]);
            std::swap(im[i], im[j]);
        }
    }
    for (size_t len = 2; len <= n; len <<= 1) {
        const double ang = -2.0 * kPi / static_cast<double>(len);
        const double w_re = std::cos(ang);
        const double w_im = std::sin(ang);
        for (size_t i = 0; i < n; i += len) {
            double cur_re = 1.0;
            double cur_im = 0.0;
            for (size_t k = 0; k < len / 2; ++k) {
                const double u_re = re[i + k];
                const double u_im = im[i + k];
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
}

double compute_yin_cmndf_median(
    const std::vector<float>& audio_hpf,
    const std::vector<double>& frame_e_db,
    const std::vector<uint8_t>& voiced_mask
) {
    constexpr size_t kTauMin = 14;   // int(16000 / 1100)
    constexpr size_t kTauMax = 320;  // 16000 / 50
    constexpr size_t kIntLen = 320;
    constexpr size_t kFrameLen = kIntLen + kTauMax;  // 640
    constexpr size_t kHalf = kFrameLen / 2;          // 320
    constexpr size_t kFftAcf = 1024;
    constexpr size_t kFftSpec = 512;

    std::vector<double> padded(audio_hpf.size() + 2 * kHalf, 0.0);
    for (size_t i = 0; i < audio_hpf.size(); ++i) {
        padded[kHalf + i] = static_cast<double>(audio_hpf[i]);
    }

    std::vector<double> hann512(kFftSpec, 0.0);
    for (size_t i = 0; i < kFftSpec; ++i) {
        hann512[i] = 0.5 * (1.0 - std::cos(2.0 * kPi * static_cast<double>(i) / (kFftSpec - 1)));
    }

    std::vector<double> cmndf_mins;
    cmndf_mins.reserve(frame_e_db.size());

    std::vector<double> re_spec(kFftSpec), im_spec(kFftSpec);
    std::vector<double> re_x(kFftAcf), im_x(kFftAcf);
    std::vector<double> re_y(kFftAcf), im_y(kFftAcf);
    std::vector<double> re_p(kFftAcf), im_p(kFftAcf);
    std::vector<double> cum_sq(kFrameLen + 1, 0.0);
    std::vector<double> d_tau(kTauMax + 1, 0.0);

    for (size_t t = 0; t < frame_e_db.size(); ++t) {
        if (!voiced_mask[t]) continue;
        if (frame_e_db[t] <= -55.0) {
            cmndf_mins.push_back(1.0);
            continue;
        }
        const size_t start = t * kHop16k;
        const double* buf = padded.data() + start;

        double e_base = 0.0;
        for (size_t j = 0; j < kIntLen; ++j) {
            e_base += buf[j] * buf[j];
        }
        if (e_base <= 1e-10) {
            cmndf_mins.push_back(1.0);
            continue;
        }

        // LF (50..1200 Hz) vs HF (3500..8000 Hz) check
        for (size_t i = 0; i < kFftSpec; ++i) {
            re_spec[i] = buf[i] * hann512[i];
            im_spec[i] = 0.0;
        }
        fft_radix2_double(re_spec, im_spec);
        double lf_e = 0.0;
        double hf_e = 0.0;
        double tot_e = 0.0;
        for (size_t k = 2; k <= kFftSpec / 2; ++k) {
            const double p = re_spec[k] * re_spec[k] + im_spec[k] * im_spec[k];
            tot_e += p;
            if (k < 39) lf_e += p;
            if (k >= 112 && k < 256) hf_e += p;
        }
        if (lf_e < 0.25 * hf_e && lf_e < 0.12 * tot_e) {
            cmndf_mins.push_back(1.0);
            continue;
        }

        cum_sq[0] = 0.0;
        for (size_t i = 0; i < kFrameLen; ++i) {
            cum_sq[i + 1] = cum_sq[i] + buf[i] * buf[i];
        }

        std::fill(re_x.begin(), re_x.end(), 0.0);
        std::fill(im_x.begin(), im_x.end(), 0.0);
        std::fill(re_y.begin(), re_y.end(), 0.0);
        std::fill(im_y.begin(), im_y.end(), 0.0);
        for (size_t i = 0; i < kIntLen; ++i) re_x[i] = buf[i];
        for (size_t i = 0; i < kFrameLen; ++i) re_y[i] = buf[i];

        fft_radix2_double(re_x, im_x);
        fft_radix2_double(re_y, im_y);

        // IFFT(conj(X) * Y) via conj(FFT(conj(conj(X) * Y))) / N
        for (size_t k = 0; k < kFftAcf; ++k) {
            const double prod_re = re_x[k] * re_y[k] + im_x[k] * im_y[k];
            const double prod_im = re_x[k] * im_y[k] - im_x[k] * re_y[k];
            re_p[k] = prod_re;
            im_p[k] = -prod_im;
        }
        fft_radix2_double(re_p, im_p);

        double running = 0.0;
        double global_min = 1.0;
        for (size_t tau = 1; tau <= kTauMax; ++tau) {
            const double acf = re_p[tau] / static_cast<double>(kFftAcf);
            const double diff = std::max(
                0.0, e_base + (cum_sq[tau + kIntLen] - cum_sq[tau]) - 2.0 * acf);
            d_tau[tau] = diff;
            running += diff;
            if (tau >= kTauMin) {
                const double cmndf_val = running > 1e-12
                    ? (diff * static_cast<double>(tau) / running)
                    : 1.0;
                global_min = std::min(global_min, cmndf_val);
            }
        }
        cmndf_mins.push_back(global_min);
    }

    if (cmndf_mins.empty()) return 1.0;
    return linear_percentile(std::move(cmndf_mins), 50.0);
}

std::pair<double, double> band_ratios(
    const float* seg, size_t len, uint32_t sr, size_t n_fft
) {
    if (len < 64) return {0.0, 0.0};
    std::vector<float> re(n_fft, 0.0f);
    std::vector<float> im(n_fft, 0.0f);
    const size_t copy_len = std::min(len, n_fft);
    for (size_t i = 0; i < copy_len; ++i) {
        const double w = 0.5 * (1.0 - std::cos(
            2.0 * kPi * static_cast<double>(i) / static_cast<double>(len - 1)));
        re[i] = static_cast<float>(static_cast<double>(seg[i]) * w);
    }
    FeatureExtractor::fft_radix2(re, im);

    const size_t n_bins = n_fft / 2 + 1;
    double total = 1e-12;
    double low = 0.0;
    double hf = 0.0;
    const double bin_hz = static_cast<double>(sr) / static_cast<double>(n_fft);
    for (size_t k = 0; k < n_bins; ++k) {
        const double p = static_cast<double>(re[k]) * static_cast<double>(re[k])
            + static_cast<double>(im[k]) * static_cast<double>(im[k]);
        total += p;
        const double f = static_cast<double>(k) * bin_hz;
        if (f >= 80.0 && f <= 1000.0) low += p;
        if (f >= 4000.0 && f <= 8000.0) hf += p;
    }
    return {low / total, hf / total};
}

double voiced_autocorr_max(const float* seg, size_t len, uint32_t sr) {
    const size_t min_len = (220ULL * sr) / 16000ULL;
    if (len < std::max<size_t>(220, min_len)) return 0.0;
    double mean = 0.0;
    for (size_t i = 0; i < len; ++i) mean += static_cast<double>(seg[i]);
    mean /= static_cast<double>(len);

    std::vector<double> s(len);
    double denom = 0.0;
    for (size_t i = 0; i < len; ++i) {
        const double v = static_cast<double>(seg[i]) - mean;
        s[i] = v;
        denom += v * v;
    }
    if (denom <= 1e-12) return 0.0;

    const size_t lag_min = std::max<size_t>(1, sr / 400);
    const size_t lag_max = std::min(len / 2, static_cast<size_t>(sr / 80));
    double best = 0.0;
    for (size_t lag = lag_min; lag <= lag_max; ++lag) {
        double num = 0.0;
        const size_t n = len - lag;
        for (size_t i = 0; i < n; ++i) {
            num += s[i] * s[i + lag];
        }
        const double r = num / denom;
        if (r > best) best = r;
    }
    return std::clamp(best, 0.0, 1.0);
}

size_t next_pow2(size_t v) {
    size_t p = 1;
    while (p < v) p <<= 1;
    return p;
}

} // namespace

bool calibrate_output_is_finite(const RvcCalibrateOutput& out) {
    return std::isfinite(out.index_rate)
        && std::isfinite(out.protect)
        && std::isfinite(out.rms_mix_rate)
        && std::isfinite(out.diagnostics.user_median_f0_hz)
        && std::isfinite(out.diagnostics.target_f0_hz)
        && std::isfinite(out.diagnostics.voiced_duration_s)
        && std::isfinite(out.diagnostics.input_peak_dbfs)
        && std::isfinite(out.diagnostics.noise_floor_dbfs)
        && std::isfinite(out.diagnostics.snr_db);
}

nlohmann::json calibrate_output_to_json(const RvcCalibrateOutput& out) {
    return {
        {"pitch_shift", out.pitch_shift},
        {"index_rate", out.index_rate},
        {"protect", out.protect},
        {"rms_mix_rate", out.rms_mix_rate},
        {"diagnostics", {
            {"user_median_f0_hz", out.diagnostics.user_median_f0_hz},
            {"target_f0_hz", out.diagnostics.target_f0_hz},
            {"voiced_frames", out.diagnostics.voiced_frames},
            {"voiced_duration_s", out.diagnostics.voiced_duration_s},
            {"input_peak_dbfs", out.diagnostics.input_peak_dbfs},
            {"noise_floor_dbfs", out.diagnostics.noise_floor_dbfs},
            {"snr_db", out.diagnostics.snr_db},
            {"has_index", out.diagnostics.has_index},
        }},
    };
}

CalibrateStatus run_calibration(
    const float* audio_16k,
    size_t n_samples,
    const SculptorParams& sculptor,
    const IndexSearch* index,
    uint32_t model_sr,
    uint32_t emb_dim,
    const CalibrationEngineOps& ops,
    RvcCalibrateOutput& out,
    std::string& reason
) {
    out = RvcCalibrateOutput{};
    reason.clear();

    if (emb_dim == 0 || model_sr < 16000 || model_sr % 100 != 0) {
        reason = "invalid model sample_rate or emb_dim";
        return CalibrateStatus::Internal;
    }
    if (!ops.extract_f0_100hz || !ops.extract_features_50hz || !ops.synthesize) {
        reason = "calibration engine callbacks are not configured";
        return CalibrateStatus::Internal;
    }

    // Gate 1: Finite, 320-sample aligned, duration in [1.0, 10.0] s
    if (audio_16k == nullptr || n_samples == 0) {
        reason = "input audio buffer is empty or invalid";
        return CalibrateStatus::InvalidArgument;
    }
    for (size_t i = 0; i < n_samples; ++i) {
        if (!std::isfinite(audio_16k[i])) {
            reason = "input audio contains non-finite samples";
            return CalibrateStatus::InvalidArgument;
        }
    }
    if (n_samples % kInputFrameSamples != 0) {
        reason = format_reason(
            "input length %zu is not a multiple of %zu samples",
            n_samples, kInputFrameSamples);
        return CalibrateStatus::InvalidArgument;
    }
    const double duration_s = static_cast<double>(n_samples) / static_cast<double>(kSampleRate);
    if (duration_s < 1.0 || duration_s > 10.0) {
        reason = format_reason(
            "input duration %.2fs outside [1.0, 10.0]s", duration_s);
        return CalibrateStatus::InvalidArgument;
    }

    // Gate 2: Clipping on raw un-normalized PCM
    double peak = 0.0;
    size_t clip_count = 0;
    for (size_t i = 0; i < n_samples; ++i) {
        const double a = std::fabs(static_cast<double>(audio_16k[i]));
        if (a > peak) peak = a;
        if (a >= 0.999) ++clip_count;
    }
    const double input_peak_dbfs = 20.0 * std::log10(std::max(peak, 1e-12));
    const double clip_ratio = static_cast<double>(clip_count) / static_cast<double>(n_samples);
    if (peak >= 0.999 && clip_ratio >= 0.001) {
        reason = format_reason(
            "input audio is clipping (peak=%.4f, peak_dbfs=%.2f, clip_ratio=%.4f)",
            peak, input_peak_dbfs, clip_ratio);
        return CalibrateStatus::InvalidArgument;
    }

    // Gate 3: Silence on raw un-normalized PCM (100 Hz grid, centered 320-sample RMS)
    const size_t n_frames = n_samples / kHop16k;
    std::vector<double> frame_e_db(n_frames, -240.0);
    double max_frame_db = -240.0;
    for (size_t t = 0; t < n_frames; ++t) {
        const size_t center = t * kHop16k;
        const size_t s = center >= kHop16k ? center - kHop16k : 0;
        const size_t e = std::min(n_samples, center + kHop16k);
        const size_t width = std::max<size_t>(1, e - s);
        double sum_sq = 0.0;
        for (size_t i = s; i < e; ++i) {
            const double v = static_cast<double>(audio_16k[i]);
            sum_sq += v * v;
        }
        const double rms = std::sqrt(sum_sq / static_cast<double>(width));
        const double db = 20.0 * std::log10(std::max(rms, 1e-12));
        frame_e_db[t] = db;
        if (t == 0 || db > max_frame_db) max_frame_db = db;
    }
    if (input_peak_dbfs < -50.0 || max_frame_db < -55.0) {
        reason = format_reason(
            "input audio is silent or too quiet (input_peak=%.2f dBFS, max_frame=%.2f dBFS)",
            input_peak_dbfs, max_frame_db);
        return CalibrateStatus::InvalidArgument;
    }

    // Gate 4: Single-pass 48 Hz HPF + F0 + HuBERT
    std::vector<float> raw_audio(audio_16k, audio_16k + n_samples);
    const std::vector<float> audio_hpf = RVCInferencer::highpass_48hz(raw_audio);

    std::vector<float> f0_100;
    std::vector<float> feats_50;
    try {
        f0_100 = ops.extract_f0_100hz(audio_hpf);
        feats_50 = ops.extract_features_50hz(audio_hpf);
    } catch (const std::exception& e) {
        reason = std::string("feature extraction failed: ") + e.what();
        return CalibrateStatus::InferenceFailed;
    } catch (...) {
        reason = "feature extraction failed with unknown error";
        return CalibrateStatus::Internal;
    }

    if (f0_100.size() > n_frames) {
        f0_100.resize(n_frames);
    } else if (f0_100.size() < n_frames) {
        f0_100.resize(n_frames, 0.0f);
    }
    for (float& f : f0_100) {
        if (!std::isfinite(f) || f < kF0Min || f > kF0Max) {
            f = 0.0f;
        }
    }

    if (feats_50.empty() || feats_50.size() % emb_dim != 0) {
        reason = "HuBERT feature shape is invalid during calibration";
        return CalibrateStatus::InferenceFailed;
    }
    for (float v : feats_50) {
        if (!std::isfinite(v)) {
            reason = "HuBERT features contain non-finite values";
            return CalibrateStatus::InferenceFailed;
        }
    }
    const size_t n_50 = feats_50.size() / emb_dim;

    // Gate 5: Voiced frames, digital-zero exclusion, cliff guard, SNR
    std::vector<uint8_t> voiced_mask(n_frames, 0);
    std::vector<double> voiced_f0;
    std::vector<double> voiced_e;
    voiced_f0.reserve(n_frames);
    voiced_e.reserve(n_frames);

    for (size_t t = 0; t < n_frames; ++t) {
        if (f0_100[t] > 0.0f && frame_e_db[t] > -55.0) {
            voiced_mask[t] = 1;
            voiced_f0.push_back(static_cast<double>(f0_100[t]));
            voiced_e.push_back(frame_e_db[t]);
        }
    }
    const uint32_t voiced_frames = static_cast<uint32_t>(voiced_f0.size());
    const double voiced_duration_s = 0.01 * static_cast<double>(voiced_frames);
    const double voiced_ratio =
        static_cast<double>(voiced_frames) / static_cast<double>(std::max<size_t>(1, n_frames));
    const double user_median_f0 = voiced_frames > 0
        ? linear_percentile(voiced_f0, 50.0) : 0.0;
    const double speech_dbfs = voiced_frames > 0
        ? linear_percentile(voiced_e, 50.0)
        : linear_percentile(frame_e_db, 85.0);

    std::vector<double> active_e;
    active_e.reserve(n_frames);
    for (double db : frame_e_db) {
        if (db > -120.0) active_e.push_back(db);
    }
    if (active_e.empty()) {
        active_e = frame_e_db;
    }
    const double p3_e = linear_percentile(active_e, 3.0);
    const double p5_e = linear_percentile(active_e, 5.0);
    const double p10_e = linear_percentile(active_e, 10.0);

    double noise_floor_dbfs = 0.0;
    if ((p10_e - p3_e) > 6.0 && !(p3_e < -80.0 && p10_e > -55.0)) {
        noise_floor_dbfs = p3_e;
    } else if (voiced_ratio > 0.70) {
        noise_floor_dbfs = p5_e;
    } else {
        noise_floor_dbfs = p10_e;
        std::vector<double> unvoiced_e;
        unvoiced_e.reserve(n_frames);
        for (size_t t = 0; t < n_frames; ++t) {
            if (!voiced_mask[t] && frame_e_db[t] > -120.0) {
                unvoiced_e.push_back(frame_e_db[t]);
            }
        }
        if (unvoiced_e.size() >= 20) {
            noise_floor_dbfs = std::min(
                noise_floor_dbfs, linear_percentile(std::move(unvoiced_e), 15.0));
        }
    }
    const double snr_db = speech_dbfs - noise_floor_dbfs;

    const bool has_index = index != nullptr
        && index->loaded()
        && index->ntotal() > 0
        && index->feature_dim() == emb_dim;

    // Gate 6: Noise-crushed F0 priority before Gate 7
    if (voiced_frames < 50 && noise_floor_dbfs > -45.0 && snr_db < 10.0) {
        reason = format_reason(
            "low SNR (%.2f dB < 10.0 dB, noise_floor=%.2f dBFS)",
            snr_db, noise_floor_dbfs);
        return CalibrateStatus::InvalidArgument;
    }

    // Gate 7: Minimum voiced speech
    if (voiced_frames < 50) {
        reason = format_reason(
            "insufficient voiced speech (%u frames / %.2fs < 0.50 s)",
            voiced_frames, voiced_duration_s);
        return CalibrateStatus::InvalidArgument;
    }

    // Gate 8: Low SNR with continuous-singing relaxation
    double voiced_cmndf_med = 1.0;
    if (voiced_ratio > 0.90 && noise_floor_dbfs > -40.0 && noise_floor_dbfs <= -25.0) {
        voiced_cmndf_med = compute_yin_cmndf_median(audio_hpf, frame_e_db, voiced_mask);
    }
    const bool relax_continuous_snr = voiced_ratio > 0.90 && (
        noise_floor_dbfs <= -40.0
        || (voiced_cmndf_med <= 0.08 && noise_floor_dbfs <= -25.0));
    if (!relax_continuous_snr && noise_floor_dbfs > -55.0 && snr_db < 10.0) {
        reason = format_reason(
            "low SNR (%.2f dB < 10.0 dB, noise_floor=%.2f dBFS)",
            snr_db, noise_floor_dbfs);
        return CalibrateStatus::InvalidArgument;
    }

    // Step 1: pitch_shift
    const double raw_semitones = 12.0 * std::log2(
        static_cast<double>(sculptor.target_f0) / user_median_f0);
    const int32_t pitch_shift = static_cast<int32_t>(
        std::clamp(static_cast<int>(std::nearbyint(raw_semitones)), -12, 12));
    auto [pitch_100, pitchf_100] = RVCInferencer::f0_to_pitch(
        f0_100, pitch_shift, n_frames, /*interpolate_unvoiced=*/false);

    // Step 2: index_rate sweep over {0.0, 0.25, 0.50, 0.75, 1.0}
    double index_rate = 0.0;
    std::vector<float> blended_50 = feats_50;
    if (has_index) {
        auto search_res = index->search_with_centroids(feats_50, emb_dim);
        blended_50 = std::move(search_res.blended);
        const auto& centroids_50 = search_res.nearest_centroids;

        std::vector<uint8_t> v_50(n_50, 0);
        bool any_v50 = false;
        for (size_t k = 0; k < n_50; ++k) {
            const size_t f0 = std::min(2 * k, n_frames - 1);
            const size_t f1 = std::min(2 * k + 1, n_frames - 1);
            if (voiced_mask[f0] || voiced_mask[f1]) {
                v_50[k] = 1;
                any_v50 = true;
            }
        }
        if (!any_v50) {
            std::fill(v_50.begin(), v_50.end(), 1);
        }

        std::vector<size_t> voiced_50_idx;
        voiced_50_idx.reserve(n_50);
        for (size_t k = 0; k < n_50; ++k) {
            if (v_50[k]) voiced_50_idx.push_back(k);
        }

        std::vector<double> h_norms(voiced_50_idx.size());
        for (size_t idx_i = 0; idx_i < voiced_50_idx.size(); ++idx_i) {
            const float* h = feats_50.data() + voiced_50_idx[idx_i] * emb_dim;
            double sq = 0.0;
            for (size_t c = 0; c < emb_dim; ++c) {
                const double hv = static_cast<double>(h[c]);
                sq += hv * hv;
            }
            h_norms[idx_i] = std::sqrt(sq) + 1e-12;
        }

        std::array<double, 5> d_bars{};
        std::array<double, 5> cos_vals{};
        for (size_t g = 0; g < kIndexRateGrid.size(); ++g) {
            const double r = kIndexRateGrid[g];
            double cos_sum = 0.0;
            double dist_sum = 0.0;
            for (size_t idx_i = 0; idx_i < voiced_50_idx.size(); ++idx_i) {
                const size_t k = voiced_50_idx[idx_i];
                const float* h = feats_50.data() + k * emb_dim;
                const float* hat = blended_50.data() + k * emb_dim;
                const float* cen = centroids_50.data() + k * emb_dim;
                double dot_ht = 0.0;
                double t_sq = 0.0;
                double d_sq = 0.0;
                for (size_t c = 0; c < emb_dim; ++c) {
                    const double hv = static_cast<double>(h[c]);
                    const double tv = (1.0 - r) * hv + r * static_cast<double>(hat[c]);
                    const double dv = tv - static_cast<double>(cen[c]);
                    dot_ht += hv * tv;
                    t_sq += tv * tv;
                    d_sq += dv * dv;
                }
                const double t_norm = std::sqrt(t_sq) + 1e-12;
                cos_sum += dot_ht / (h_norms[idx_i] * t_norm);
                dist_sum += std::sqrt(d_sq);
            }
            const double count_v = static_cast<double>(voiced_50_idx.size());
            cos_vals[g] = cos_sum / count_v;
            d_bars[g] = dist_sum / count_v;
        }

        const double d0 = d_bars[0] + 1e-12;
        std::array<double, 5> g_timbre{};
        double g_max = -std::numeric_limits<double>::infinity();
        for (size_t g = 0; g < kIndexRateGrid.size(); ++g) {
            g_timbre[g] = (d0 - d_bars[g]) / d0;
            if (g_timbre[g] > g_max) g_max = g_timbre[g];
        }

        constexpr double kLamC = 2.5;
        constexpr double kLamR = 0.20;
        double best_j = -1e18;
        size_t best_idx = 0;
        for (size_t g = 0; g < kIndexRateGrid.size(); ++g) {
            const double r = kIndexRateGrid[g];
            const double g_hat = g_max > 1e-9 ? g_timbre[g] / (g_max + 1e-12) : 0.0;
            const double loss_c = 1.0 - cos_vals[g];
            const double j_val = g_hat - kLamC * loss_c - kLamR * (r * r);
            if (j_val > best_j) {
                best_j = j_val;
                best_idx = g;
            }
        }

        if (g_max < 0.05) {
            index_rate = 0.0;
        } else {
            while (best_idx > 0 && cos_vals[best_idx] < 0.70) {
                --best_idx;
            }
            index_rate = kIndexRateGrid[best_idx];
        }
    }

    std::vector<float> feats_idx_50(feats_50.size());
    for (size_t i = 0; i < feats_50.size(); ++i) {
        feats_idx_50[i] = static_cast<float>(
            (1.0 - index_rate) * static_cast<double>(feats_50[i])
            + index_rate * static_cast<double>(blended_50[i]));
    }
    const std::vector<float> feats_idx_100 =
        RVCInferencer::upsample_features(feats_idx_50, n_frames, emb_dim);

    // Step 3: protect sweep over {0.0, 0.15, 0.33, 0.50} (realtime polarity)
    std::vector<size_t> u_cons_idx;
    u_cons_idx.reserve(n_frames);
    const double cons_thresh = std::max(-50.0, noise_floor_dbfs + 6.0);
    for (size_t t = 0; t < n_frames; ++t) {
        if (f0_100[t] <= 0.0f && frame_e_db[t] > cons_thresh) {
            u_cons_idx.push_back(t);
        }
    }

    const size_t hop_y = model_sr / 100;
    const size_t expected_y_samples = n_frames * hop_y;
    const auto run_synthesize = [&](const std::vector<float>& feats_p,
                                    std::vector<float>& y_out) -> bool {
        try {
            y_out = ops.synthesize(feats_p, pitchf_100, pitch_100);
        } catch (const std::exception& e) {
            reason = std::string("synthesis failed during calibration: ") + e.what();
            return false;
        } catch (...) {
            reason = "synthesis failed with unknown error during calibration";
            return false;
        }
        if (y_out.empty() || y_out.size() < expected_y_samples) {
            reason = format_reason(
                "synthesis output too short (%zu < %zu)", y_out.size(), expected_y_samples);
            return false;
        }
        y_out.resize(expected_y_samples);
        for (float v : y_out) {
            if (!std::isfinite(v)) {
                reason = "synthesis output contains non-finite samples";
                return false;
            }
        }
        return true;
    };

    double protect = 0.33;
    std::vector<float> y_step3;
    const std::vector<float> empty_tail;

    if (!has_index || index_rate == 0.0 || u_cons_idx.size() < 5) {
        protect = 0.33;
        std::vector<float> feats_prot = feats_idx_100;
        RVCInferencer::apply_realtime_protect(
            feats_prot, feats_50, pitchf_100, 0, 0, n_50, emb_dim, static_cast<float>(protect));
        if (!run_synthesize(feats_prot, y_step3)) {
            return CalibrateStatus::InferenceFailed;
        }
    } else {
        std::vector<std::pair<size_t, size_t>> seam_pairs;
        for (size_t t : u_cons_idx) {
            if (t > 0 && f0_100[t - 1] > 0.0f) seam_pairs.emplace_back(t, t - 1);
            if (t + 1 < n_frames && f0_100[t + 1] > 0.0f) seam_pairs.emplace_back(t, t + 1);
        }

        std::vector<double> dry_hf_ratios;
        dry_hf_ratios.reserve(u_cons_idx.size());
        for (size_t t : u_cons_idx) {
            const size_t s = t * kHop16k >= 80 ? t * kHop16k - 80 : 0;
            const size_t e = std::min(n_samples, t * kHop16k + 240);
            const auto [low_x, hf_x] = band_ratios(audio_16k + s, e - s, kSampleRate, 512);
            (void)low_x;
            dry_hf_ratios.push_back(hf_x);
        }

        struct ProtectCandidate {
            double p = 0.0;
            double l_harm = 0.0;
            double e_hf = 0.0;
            double d_seam = 0.0;
            std::vector<float> y;
        };
        std::vector<ProtectCandidate> candidates(kProtectGrid.size());
        const size_t half_y = hop_y / 2;
        const size_t n_fft_y = next_pow2(std::max<size_t>(512, 2 * hop_y));

        for (size_t idx_p = 0; idx_p < kProtectGrid.size(); ++idx_p) {
            const double p = kProtectGrid[idx_p];
            std::vector<float> feats_p = feats_idx_100;
            const std::vector<float>& unidx_tail = (p < 0.5) ? feats_50 : empty_tail;
            RVCInferencer::apply_realtime_protect(
                feats_p, unidx_tail, pitchf_100, 0, 0, n_50, emb_dim, static_cast<float>(p));

            std::vector<float> y_p;
            if (!run_synthesize(feats_p, y_p)) {
                return CalibrateStatus::InferenceFailed;
            }

            double harm_sum = 0.0;
            double hf_sum = 0.0;
            for (size_t idx_k = 0; idx_k < u_cons_idx.size(); ++idx_k) {
                const size_t t = u_cons_idx[idx_k];
                const size_t s = t * hop_y >= half_y ? t * hop_y - half_y : 0;
                const size_t e = std::min(y_p.size(), t * hop_y + hop_y + half_y);
                const size_t seg_len = e > s ? e - s : 0;
                const auto [low_y, hf_y] = band_ratios(y_p.data() + s, seg_len, model_sr, n_fft_y);
                const double r_max = voiced_autocorr_max(y_p.data() + s, seg_len, model_sr);
                harm_sum += 0.55 * low_y + 0.45 * r_max;
                hf_sum += std::fabs(std::log((hf_y + 1e-4) / (dry_hf_ratios[idx_k] + 1e-4)));
            }
            const double l_harm = harm_sum / static_cast<double>(u_cons_idx.size());
            const double e_hf = hf_sum / static_cast<double>(u_cons_idx.size());

            double d_seam = 0.0;
            if (!seam_pairs.empty()) {
                double seam_sum = 0.0;
                for (const auto& [u, v] : seam_pairs) {
                    const float* fu = feats_p.data() + u * emb_dim;
                    const float* fv = feats_p.data() + v * emb_dim;
                    double sq = 0.0;
                    for (size_t c = 0; c < emb_dim; ++c) {
                        const double dv = static_cast<double>(fu[c]) - static_cast<double>(fv[c]);
                        sq += dv * dv;
                    }
                    seam_sum += std::sqrt(sq);
                }
                d_seam = seam_sum / static_cast<double>(seam_pairs.size());
            }

            candidates[idx_p] = ProtectCandidate{p, l_harm, e_hf, d_seam, std::move(y_p)};
        }

        const double seam_base = std::max(candidates[0].d_seam, 1e-6);
        double max_harm = 0.25;
        double max_hf = 0.40;
        for (const auto& c : candidates) {
            if (c.l_harm > max_harm) max_harm = c.l_harm;
            if (c.e_hf > max_hf) max_hf = c.e_hf;
        }

        double best_jp = 1e18;
        size_t best_p_idx = 0;
        for (size_t idx_p = 0; idx_p < candidates.size(); ++idx_p) {
            const auto& c = candidates[idx_p];
            const double h_norm = c.l_harm / max_harm;
            const double hf_norm = c.e_hf / max_hf;
            const double s_norm = seam_pairs.empty() ? 0.0 : (c.d_seam / seam_base);
            const double jp = 0.50 * h_norm + 0.35 * hf_norm + 0.15 * s_norm;
            if (jp < best_jp) {
                best_jp = jp;
                best_p_idx = idx_p;
            }
        }
        protect = kProtectGrid[best_p_idx];
        y_step3 = std::move(candidates[best_p_idx].y);
    }

    // Step 4: rms_mix_rate sweep over {0.0, 0.25, 0.50, 0.75, 1.0} (realtime polarity)
    const std::vector<float> in_rms_30 =
        RVCInferencer::compute_rms_curve(audio_16k, n_samples, 1920, 480);
    const std::vector<float> out_rms_raw_30 = RVCInferencer::compute_rms_curve(
        y_step3.data(), y_step3.size(), model_sr * 3 / 25, model_sr * 3 / 100);

    const size_t n_grid = in_rms_30.size();
    const double quiet_ceil_db = std::max(-36.5, noise_floor_dbfs + 6.0);
    std::vector<size_t> g_voiced;
    std::vector<size_t> g_quiet;
    g_voiced.reserve(n_grid);
    g_quiet.reserve(n_grid);

    size_t max_rms_idx = 0;
    for (size_t g = 0; g < n_grid; ++g) {
        if (in_rms_30[g] > in_rms_30[max_rms_idx]) max_rms_idx = g;
        const size_t t_center = std::min(n_frames - 1, (g * 480) / kHop16k);
        const size_t t_lo = t_center >= 3 ? t_center - 3 : 0;
        const size_t t_hi = std::min(n_frames, t_center + 4);
        bool has_voiced = false;
        for (size_t t = t_lo; t < t_hi; ++t) {
            if (voiced_mask[t]) {
                has_voiced = true;
                break;
            }
        }
        const double in_rms_db_g = 20.0 * std::log10(
            std::max(static_cast<double>(in_rms_30[g]), 1e-12));
        if (in_rms_30[g] >= 0.02f && has_voiced) {
            g_voiced.push_back(g);
        } else if (in_rms_30[g] < 0.015f || (in_rms_db_g <= quiet_ceil_db && !has_voiced)) {
            g_quiet.push_back(g);
        }
    }
    if (g_voiced.empty() && n_grid > 0) {
        g_voiced.push_back(max_rms_idx);
    }

    const double w_noise = noise_floor_dbfs > -42.0 ? 1.2 : 0.8;
    double best_jm = 1e18;
    double rms_mix_rate = 0.0;

    for (double m : kRmsMixGrid) {
        std::vector<float> y_pre = y_step3;
        RVCInferencer::apply_realtime_rms_mix_pre_limit(
            audio_16k, n_samples, y_pre, model_sr, static_cast<float>(m));

        // Measure P_clip BEFORE limit_peak(0.99f)
        size_t clip_samples = 0;
        for (float v : y_pre) {
            if (std::fabs(static_cast<double>(v)) >= 0.989) ++clip_samples;
        }
        const double p_clip = !y_pre.empty()
            ? static_cast<double>(clip_samples) / static_cast<double>(y_pre.size())
            : 0.0;

        RVCInferencer::limit_peak(y_pre, kOutputPeak);
        const std::vector<float> out_rms_30 = RVCInferencer::compute_rms_curve(
            y_pre.data(), y_pre.size(), model_sr * 3 / 25, model_sr * 3 / 100);
        const size_t m_n = std::min({in_rms_30.size(), out_rms_30.size(), out_rms_raw_30.size()});

        double e_env = 0.0;
        {
            double sq_sum = 0.0;
            size_t cnt = 0;
            for (size_t g : g_voiced) {
                if (g >= m_n) continue;
                const double diff = 20.0 * std::log10(
                    (static_cast<double>(out_rms_30[g]) + 1e-6)
                    / (static_cast<double>(in_rms_30[g]) + 1e-6));
                sq_sum += diff * diff;
                ++cnt;
            }
            if (cnt > 0) e_env = std::sqrt(sq_sum / static_cast<double>(cnt));
        }

        double b_noise = 0.0;
        {
            double sum = 0.0;
            size_t cnt = 0;
            for (size_t g : g_quiet) {
                if (g >= m_n) continue;
                const double db_vs_in = 20.0 * std::log10(
                    (static_cast<double>(out_rms_30[g]) + 1e-6)
                    / (static_cast<double>(in_rms_30[g]) + 1e-6));
                const double db_vs_raw = (in_rms_30[g] >= 0.005f)
                    ? 20.0 * std::log10(
                        (static_cast<double>(out_rms_30[g]) + 1e-6)
                        / (static_cast<double>(out_rms_raw_30[g]) + 1e-6))
                    : 0.0;
                sum += std::max(0.0, std::max(db_vs_in, db_vs_raw) - 3.0);
                ++cnt;
            }
            if (cnt > 0) b_noise = sum / static_cast<double>(cnt);
        }

        const double jm = 1.0 * e_env + w_noise * b_noise + 100.0 * p_clip;
        if (jm < best_jm) {
            best_jm = jm;
            rms_mix_rate = m;
        }
    }

    out.pitch_shift = pitch_shift;
    out.index_rate = index_rate;
    out.protect = protect;
    out.rms_mix_rate = rms_mix_rate;
    out.diagnostics.user_median_f0_hz = user_median_f0;
    out.diagnostics.target_f0_hz = static_cast<double>(sculptor.target_f0);
    out.diagnostics.voiced_frames = voiced_frames;
    out.diagnostics.voiced_duration_s = voiced_duration_s;
    out.diagnostics.input_peak_dbfs = input_peak_dbfs;
    out.diagnostics.noise_floor_dbfs = noise_floor_dbfs;
    out.diagnostics.snr_db = snr_db;
    out.diagnostics.has_index = has_index;

    if (!calibrate_output_is_finite(out)) {
        reason = "calibration produced non-finite output metrics";
        return CalibrateStatus::Internal;
    }

    return CalibrateStatus::Ok;
}

} // namespace rvc
