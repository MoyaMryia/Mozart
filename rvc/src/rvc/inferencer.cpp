#include "rvc/inferencer.hpp"
#include "rvc/realtime_geometry.hpp"
// 搬运自 Mozart-Old/rvc-backend/src/rvc/inferencer.cpp，改动：裁掉 filter_radius
//（只保存未参与计算的死参数，SPEC-03 v1 不暴露）。
#include "rvc/profile.hpp"
#include "rvc/resample.hpp"
#include "mozart/frame.h"
#include <future>
#include <cstdlib>
#include <spdlog/spdlog.h>
#include <array>
#include <cmath>
#include <algorithm>
#include <limits>
#include <random>
#include <span>

namespace rvc {

namespace {

constexpr size_t kHop16k = kRealtimeFeatureHop;
constexpr double kF0FrameSeconds = 1.0 / kRealtimeFeatureFrameRate;
constexpr float kF0Min = 50.0f;
constexpr float kF0Max = 1100.0f;
constexpr size_t kPad16k = 16000;
constexpr size_t kPadFrames = kPad16k / kHop16k;
constexpr float kOutputPeak = 0.99f;
constexpr size_t kRmvpeRightEdgeFrames = 1;
constexpr size_t kRmvpeTrimmedFrames = 3 + kRmvpeRightEdgeFrames;
constexpr size_t kGeneratorFrames = 200;
// 内层 pad 的缩放基准：流式契约生成器 T=398（pad 1 s）。
// 主窗不按比例缩放，由 HuBERT 帧数反推，见 offline_window_geometry。
constexpr size_t kWindowReferenceFrames = 398;
// HuBERT 卷积栈：hop 320 样本、感受野 400 样本，对 L 样本输出
// floor((L-400)/320)+1 帧。feature_extractor.cpp 实时引擎校验常量
// 44800→139 帧可验证此公式。
constexpr size_t kHubertHop16k = kRealtimeHubertHop;
constexpr size_t kHubertReceptive16k = kRealtimeHubertReceptive;
// 短交叉淡化：不再固定 50% 重叠，避免把两套噪声/相位混满整段。
constexpr size_t kCrossfade16k = 3200;
constexpr float kPi = 3.14159265358979323846f;
// 文件按 320 样本契约帧攒段，解码向上取整最多补一帧，折算到 160 样本 hop 至多 2 帧。
// 整段单次路径容忍这点补帧余量，避免“帧数严格相等”被解码补帧绊倒而误退分窗。
constexpr size_t kFullLengthFrameSlack = MOZART_INPUT_SAMPLES / kHop16k;
constexpr size_t kRealtimePitchCacheFrames = 1024;

size_t reflect_position(int64_t position, size_t length) {
    // 调用方保证 length >= 2。
    const int64_t period = 2 * (static_cast<int64_t>(length) - 1);
    position %= period;
    if (position < 0) position += period;
    if (position >= static_cast<int64_t>(length)) position = period - position;
    return static_cast<size_t>(position);
}

std::vector<float> reflect_pad(const std::vector<float>& audio, size_t pad) {
    if (audio.empty() || pad == 0) return audio;
    if (audio.size() == 1) return std::vector<float>(1 + 2 * pad, audio.front());
    std::vector<float> out(audio.size() + 2 * pad);
    for (size_t i = 0; i < out.size(); ++i) {
        const int64_t position = static_cast<int64_t>(i) - static_cast<int64_t>(pad);
        out[i] = audio[reflect_position(position, audio.size())];
    }
    return out;
}

// 按有符号起点切片；越出源首尾的位置用反射补齐。用于给分窗取整段里的
// 真实相邻音频和对应音高，只有真正越过整段边界时才反射。
template <typename T>
std::vector<T> slice_with_edge_reflect(
    const std::vector<T>& source, int64_t start, size_t count
) {
    // 调用方保证 source 至少 2 个样本。
    std::vector<T> out(count);
    for (size_t i = 0; i < count; ++i) {
        out[i] = source[reflect_position(start + static_cast<int64_t>(i), source.size())];
    }
    return out;
}

uint64_t splitmix64(uint64_t value) {
    value += 0x9e3779b97f4a7c15ULL;
    value = (value ^ (value >> 30)) * 0xbf58476d1ce4e5b9ULL;
    value = (value ^ (value >> 27)) * 0x94d049bb133111ebULL;
    return value ^ (value >> 31);
}

uint64_t noise_key(uint64_t stream, uint64_t index, uint64_t channel) {
    return splitmix64(stream ^ splitmix64(index + 0x9e3779b97f4a7c15ULL * (channel + 1)));
}

float normal_from_key(uint64_t key) {
    const uint64_t first = splitmix64(key);
    const uint64_t second = splitmix64(key ^ 0xa0761d6478bd642fULL);
    const double u1 = static_cast<double>(first >> 11) * 0x1.0p-53;
    const double u2 = static_cast<double>(second >> 11) * 0x1.0p-53;
    const double radius = std::sqrt(-2.0 * std::log(std::max(u1, 1e-12)));
    return static_cast<float>(
        radius * std::cos(2.0 * 3.14159265358979323846 * u2));
}

// 绝对时间网格激励生成（文件分窗路径使用）：按绝对帧/样本索引键噪声，
// 相邻窗重叠区天然同键同噪声；source_phase 按累计 F0 周期接续。
struct AbsoluteExcitation {
    std::vector<float> latent_noise;
    std::vector<float> source_phase;
    std::vector<float> source_noise;
};

AbsoluteExcitation build_absolute_excitation(
    size_t latent_channels,
    size_t latent_frames,
    int64_t latent_frame_start,
    size_t source_frames,
    int64_t source_frame_start,
    size_t output_per_frame,
    size_t source_dim,
    double absolute_cycles
) {
    AbsoluteExcitation out;
    out.latent_noise.resize(latent_channels * latent_frames);
    for (size_t channel = 0; channel < latent_channels; ++channel) {
        for (size_t t = 0; t < latent_frames; ++t) {
            out.latent_noise[channel * latent_frames + t] = normal_from_key(
                noise_key(0x1ULL,
                    static_cast<uint64_t>(latent_frame_start + static_cast<int64_t>(t)),
                    channel));
        }
    }
    out.source_phase.resize(source_dim);
    std::mt19937 phase_random(114514);
    std::uniform_real_distribution<float> uniform(0.0f, 1.0f);
    for (float& value : out.source_phase) value = uniform(phase_random);
    if (!out.source_phase.empty()) out.source_phase.front() = 0.0f;
    for (size_t harmonic = 0; harmonic < source_dim; ++harmonic) {
        const double cycles = absolute_cycles * static_cast<double>(harmonic + 1);
        double phase = std::fmod(
            static_cast<double>(out.source_phase[harmonic]) + cycles, 1.0);
        if (phase < 0.0) phase += 1.0;
        out.source_phase[harmonic] = static_cast<float>(phase);
    }
    out.source_noise.resize(source_frames * output_per_frame * source_dim);
    const int64_t sample_start =
        source_frame_start * static_cast<int64_t>(output_per_frame);
    for (size_t sample = 0; sample < source_frames * output_per_frame; ++sample) {
        for (size_t channel = 0; channel < source_dim; ++channel) {
            out.source_noise[sample * source_dim + channel] = normal_from_key(
                noise_key(0x2ULL,
                    static_cast<uint64_t>(sample_start + static_cast<int64_t>(sample)),
                    channel));
        }
    }
    return out;
}

void peak_normalize(std::vector<float>& audio, float ceiling) {
    float peak = 0.0f;
    for (float sample : audio) peak = std::max(peak, std::fabs(sample));
    const float scale = peak / ceiling;
    if (scale > 1.0f) {
        for (float& sample : audio) sample /= scale;
    }
}

void iir_filter(const std::array<double, 6>& b,
                const std::array<double, 6>& a,
                std::vector<double>& samples,
                double initial_value) {
    // scipy.signal.lfilter_zi(b, a), applied with the same initial endpoint
    // value as scipy.signal.filtfilt's odd-padded input.
    constexpr std::array<double, 5> zi = {
        -0.96996106627015766, 3.879844239395132,
        -5.8197663213460897, 3.8798441895727569,
        -0.96996104135180816
    };
    std::array<double, 5> state{};
    for (size_t i = 0; i < state.size(); ++i) state[i] = zi[i] * initial_value;
    for (double& sample : samples) {
        const double x = sample;
        const double y = b[0] * x + state[0];
        for (size_t i = 1; i < state.size(); ++i) {
            state[i - 1] = b[i] * x - a[i] * y + state[i];
        }
        state.back() = b.back() * x - a.back() * y;
        sample = y;
    }
}

std::vector<float> slice_or_pad(const std::vector<float>& src, size_t start, size_t count) {
    std::vector<float> out(count, 0.0f);
    if (start >= src.size()) return out;
    const size_t take = std::min(count, src.size() - start);
    std::copy_n(src.begin() + static_cast<std::ptrdiff_t>(start), take, out.begin());
    return out;
}

size_t edge_frame(int64_t t, size_t frames) {
    return static_cast<size_t>(std::clamp(t, int64_t{0}, static_cast<int64_t>(frames - 1)));
}

template <typename T>
std::vector<T> slice_with_edge_extend(const std::vector<T>& source, int64_t start, size_t count) {
    std::vector<T> out(count);
    for (size_t t = 0; t < count; ++t) out[t] = source[edge_frame(start + int64_t(t), source.size())];
    return out;
}

using IntentFrame = std::array<float, 4>;

class SculptorWindow {
public:
    SculptorWindow(RVCModel& model, size_t frames)
        : engine_(model.realtime_sculptor_engine()), frames_(frames),
          emb_dim_(model.config().emb_channels) {
        const auto cond = model.sculptor_params().cond_vector();
        inputs_ = {
            {"hubert_upsampled", {1, int64_t(frames_), int64_t(emb_dim_)},
                OnnxInput::Type::Float, std::vector<float>(frames_ * emb_dim_), {}},
            {"intent_signals", {1, int64_t(frames_), 4}, OnnxInput::Type::Float,
                std::vector<float>(frames_ * 4), {}},
            {"cond", {1, 4}, OnnxInput::Type::Float, {cond.begin(), cond.end()}, {}},
        };
    }

    void set_frame(size_t t, const float* features, const IntentFrame& intent) {
        std::copy_n(features, emb_dim_, inputs_[0].floats.data() + t * emb_dim_);
        std::copy(intent.begin(), intent.end(), inputs_[1].floats.data() + t * intent.size());
    }

    // 保留引擎输入的原始上下文，而非已经适配过的特征。
    void advance(size_t step) {
        for (auto& input : std::span(inputs_).first(2)) {
            const size_t stride = static_cast<size_t>(input.shape.back());
            std::move(input.floats.begin() + step * stride,
                      input.floats.end(), input.floats.begin());
        }
    }

    void run(size_t first, std::span<float> features,
             std::span<float> f0, std::span<float> gain_db) {
        const auto out = engine_.run(inputs_, {"outputs"});
        // 融合输出依次为 log_f0、voiced_logit、gain_db、适配后特征。
        const size_t channels = 3 + emb_dim_;
        if (out.size() != frames_ * channels) {
            throw std::runtime_error("Sculptor engine output shape is invalid");
        }
        for (size_t t = 0; t < f0.size(); ++t) {
            const float* row = out.data() + (first + t) * channels;
            f0[t] = row[1] > 0.0f ? std::clamp(std::exp(row[0]), kF0Min, kF0Max) : 0.0f;
            gain_db[t] = std::clamp(row[2], -4.0f, 4.0f);
            std::copy_n(row + 3, emb_dim_, features.data() + t * emb_dim_);
        }
    }

private:
    IEngine& engine_;
    size_t frames_;
    size_t emb_dim_;
    std::vector<OnnxInput> inputs_;
};

std::vector<float> smooth_sculptor_gain(std::span<const float> gain_db) {
    constexpr float sigma = 6.0f;
    constexpr int radius = static_cast<int>(sigma * 3.0f);
    static const auto kernel = [] {
        std::array<float, 2 * radius + 1> weights{};
        float norm = 0.0f;
        for (int k = -radius; k <= radius; ++k) {
            auto& w = weights[k + radius];
            w = std::exp(-0.5f * static_cast<float>(k * k) / (sigma * sigma));
            norm += w;
        }
        for (auto& w : weights) w /= norm;
        return weights;
    }();
    std::vector<float> result(gain_db.size());
    for (size_t t = 0; t < result.size(); ++t) {
        for (int k = -radius; k <= radius; ++k) {
            result[t] += kernel[k + radius] * gain_db[edge_frame(int64_t(t) + k, gain_db.size())];
        }
    }
    return result;
}

void apply_sculptor_gain(std::vector<float>& output, std::span<const float> gain_db,
                         uint32_t sample_rate) {
    const size_t samples_per_frame = sample_rate / kRealtimeFeatureFrameRate;
    for (size_t s = 0; s < output.size(); ++s) {
        const size_t lo = std::min(s / samples_per_frame, gain_db.size() - 1);
        const size_t hi = std::min(lo + 1, gain_db.size() - 1);
        const float frac = static_cast<float>(s % samples_per_frame) / samples_per_frame;
        const float db = gain_db[lo] * (1.0f - frac) + gain_db[hi] * frac;
        output[s] *= std::pow(10.0f, db / 20.0f);
    }
}

void apply_offline_sculptor(RVCModel& model, std::vector<float>& features,
                            std::span<const IntentFrame> intent,
                            std::span<float> f0, std::span<float> gain_db,
                            const std::atomic<bool>* cancelled) {
    // 每次提交一个 80 ms 因果块，保留定长引擎所允许的最长历史。
    // 末窗越界只延拓最后一个真实帧。
    constexpr size_t kStep = kSculptorHopFrames;
    const size_t window = derive_realtime_geometry().front_frames;
    const size_t context = window - kStep;
    const size_t frames = intent.size();
    const size_t emb_dim = model.config().emb_channels;
    SculptorWindow sculptor(model, window);
    size_t pos = 0;
    size_t keep = 0;
    while (pos < frames) {
        check_cancelled(cancelled);
        for (size_t t = keep; t < window; ++t) {
            const size_t frame = std::min(pos + t - keep, frames - 1);
            sculptor.set_frame(t, features.data() + frame * emb_dim, intent[frame]);
        }
        const size_t count = std::min(window - keep, frames - pos);
        sculptor.run(keep, std::span(features).subspan(pos * emb_dim, count * emb_dim),
                     f0.subspan(pos, count), gain_db.subspan(pos, count));
        pos += count;
        if (pos < frames) {
            sculptor.advance(kStep);
            keep = context;
        }
    }
    check_cancelled(cancelled);
}

} // namespace

OfflineWindowGeometry offline_window_geometry(
    size_t generator_frames, uint32_t model_sr
) {
    // 内层 pad 按 T/398 缩放，封顶到外层 kPad16k（F0 上下文边界），防单窗
    // 音高偏移 (kPad16k-pad_16k) 下溢；T=200/398 不触发封顶。
    const size_t pad_16k = std::min(
        (kPad16k * generator_frames / kWindowReferenceFrames / kHubertHop16k)
            * kHubertHop16k,
        kPad16k);
    // 窗输入由"HuBERT 恰好产出 T 帧"反推：L ∈ [160T+80, 160T+400)，
    // 取下界向上对齐 320。主窗取生成器输出覆盖 T*160 减两侧 pad：输出时间轴
    // 比窗输入短（卷积边缘损耗），按窗输入对称裁剪会越过输出末端补零。
    // L 超出 win+2pad 的余量落在右上下文里。T=398 的 pad/淡化与旧常量一致。
    const size_t min_input =
        generator_frames * kHop16k + (kHubertReceptive16k - kHubertHop16k);
    const size_t window_input =
        ((min_input + kHubertHop16k - 1) / kHubertHop16k) * kHubertHop16k;
    const size_t win_16k = generator_frames * kHop16k - 2 * pad_16k;
    // 短淡化对齐到 2 个 HuBERT 帧，保证 hop 仍是 160 的整数倍。
    const size_t crossfade_in =
        (std::min(kCrossfade16k, win_16k / 4) / kHubertHop16k) * kHubertHop16k;
    OfflineWindowGeometry geometry;
    geometry.pad_16k = pad_16k;
    geometry.win_16k = win_16k;
    geometry.window_input = window_input;
    geometry.crossfade_in = crossfade_in;
    geometry.hop_in = win_16k - crossfade_in;
    geometry.pad_tgt = pad_16k * model_sr / 16000;
    geometry.window_out = win_16k * model_sr / 16000;
    geometry.crossfade_out = crossfade_in * model_sr / 16000;
    return geometry;
}

RVCInferencer::RVCInferencer(
    std::shared_ptr<RVCModel> model,
    std::shared_ptr<FeatureExtractor> feature_extractor,
    uint32_t input_sample_rate,
    uint32_t output_sample_rate,
    std::string f0_method,
    int pitch_shift,
    float index_rate,
    float rms_mix_rate,
    float protect,
    int index_nprobe,
    bool manual_params
)
    : model_(model)
    , feature_extractor_(feature_extractor)
    , input_sample_rate_(input_sample_rate)
    , output_sample_rate_(output_sample_rate)
    , params_{std::move(f0_method), pitch_shift, index_rate, rms_mix_rate,
              protect, index_nprobe, manual_params}
{
    reset_realtime();
}

void RVCInferencer::set_parameters(
    std::string f0_method,
    int pitch_shift,
    float index_rate,
    float rms_mix_rate,
    float protect,
    int index_nprobe,
    bool manual_params
) {
    std::lock_guard<std::mutex> lock(params_mutex_);
    params_ = SessionParams{
        std::move(f0_method), pitch_shift, index_rate, rms_mix_rate,
        protect, index_nprobe, manual_params
    };
}

RVCInferencer::SessionParams RVCInferencer::snapshot_params() const {
    std::lock_guard<std::mutex> lock(params_mutex_);
    return params_;
}

void RVCInferencer::reset_realtime() {
    realtime_pitch_cache_.assign(kRealtimePitchCacheFrames, 0);
    realtime_pitchf_cache_.assign(kRealtimePitchCacheFrames, 0.0f);
    realtime_intent_cache_.assign(
        kRealtimePitchCacheFrames, std::array<float, 4>{0.0f, 0.0f, 0.0f, 0.0f});
    intent_state_.reset();
    realtime_random_.seed(114514);
}

void RVCInferencer::advance_realtime_silence(size_t shift_frames) {
    if (shift_frames == 0) return;
    push_realtime_pitch_cache({}, {}, shift_frames);
    // 静音跳过路径无音频可算意图，仅同步推进缓存时间轴；EMA 状态冻结，
    // 恢复语音后的首块相对 Python 训练口径存在短暂偏差（已知限制，SPEC-03 步骤 6）。
    push_realtime_intent_cache(nullptr, 0, {}, shift_frames);
}

std::pair<std::vector<int64_t>, std::vector<float>> RVCInferencer::f0_to_pitch(
    const std::vector<float>& f0, int pitch_shift, size_t frames,
    bool interpolate_unvoiced
) {
    std::vector<float> raw(frames, 0.0f);
    const size_t f0_frames = std::max(size_t{1}, f0.size());
    for (size_t t = 0; t < frames; ++t) {
        if (!f0.empty()) raw[t] = f0[std::min(t, f0_frames - 1)];
    }
    if (interpolate_unvoiced) {
        size_t first_voiced = 0;
        while (first_voiced < raw.size() && raw[first_voiced] <= 0.0f) ++first_voiced;
        if (first_voiced < raw.size()) {
            for (size_t t = 0; t < first_voiced; ++t) raw[t] = raw[first_voiced];
            size_t left = first_voiced;
            for (size_t t = first_voiced + 1; t < raw.size(); ++t) {
                if (raw[t] <= 0.0f) continue;
                const size_t right = t;
                for (size_t gap = left + 1; gap < right; ++gap) {
                    const float amount = static_cast<float>(gap - left) / static_cast<float>(right - left);
                    raw[gap] = raw[left] * (1.0f - amount) + raw[right] * amount;
                }
                left = right;
            }
            for (size_t t = left + 1; t < raw.size(); ++t) raw[t] = raw[left];
        }
    }

    std::vector<int64_t> pitch(frames, 1);
    std::vector<float> pitchf(frames, 0.0f);
    const float shift = std::pow(2.0f, static_cast<float>(pitch_shift) / 12.0f);
    const float mel_min = 1127.0f * std::log1p(kF0Min / 700.0f);
    const float mel_max = 1127.0f * std::log1p(kF0Max / 700.0f);
    for (size_t t = 0; t < frames; ++t) {
        pitchf[t] = raw[t] > 0.0f ? raw[t] * shift : 0.0f;
        if (pitchf[t] > 0.0f) {
            const float f0_mel = 1127.0f * std::log1p(pitchf[t] / 700.0f);
            const float coarse = (f0_mel - mel_min) * 254.0f / (mel_max - mel_min) + 1.0f;
            // NumPy's rint (used by the Golden path) rounds exact ties to even.
            pitch[t] = static_cast<int64_t>(std::clamp(std::nearbyint(coarse), 1.0f, 255.0f));
        }
    }
    return {std::move(pitch), std::move(pitchf)};
}

void RVCInferencer::apply_realtime_protect(
    std::vector<float>& resized_feats,
    const std::vector<float>& unindexed_tail,
    const std::vector<float>& pitchf,
    size_t skip_head_frames,
    size_t index_start_frames,
    size_t feature_frames,
    size_t emb_dim,
    float protect
) {
    if (unindexed_tail.empty()) {
        return;
    }
    for (size_t target = skip_head_frames; target < pitchf.size(); ++target) {
        if (pitchf[target] > 0.0f) continue;
        const size_t source = std::min(target / kHubertFeatureDuplication, feature_frames - 1);
        const size_t tail_off = (source - index_start_frames) * emb_dim;
        const size_t dst_off = target * emb_dim;
        for (size_t c = 0; c < emb_dim; ++c) {
            resized_feats[dst_off + c] = resized_feats[dst_off + c] * protect
                + unindexed_tail[tail_off + c] * (1.0f - protect);
        }
    }
}

// scipy.signal.butter(5, 48, btype='high', fs=16000) + filtfilt
std::vector<float> RVCInferencer::highpass_48hz(const std::vector<float>& audio) {
    if (audio.size() < 16) return audio;
    // scipy.signal.butter(5, 48, btype="high", fs=16000).
    // Keep the reference's direct-form coefficients, but use double state;
    // the same recurrence in float32 diverges on ordinary multi-second audio.
    constexpr std::array<double, 6> b = {
        0.96996064518384473, -4.8498032259192234,
        9.6996064518384468, -9.6996064518384468,
        4.8498032259192234, -0.96996064518384473
    };
    constexpr std::array<double, 6> a = {
        1.0, -4.9390018191683636, 9.7578635267395413,
        -9.6395448494134595, 4.7615067973562102,
        -0.94082365320546057
    };
    constexpr size_t pad = 18;
    if (audio.size() <= pad) return audio;
    std::vector<double> ext(audio.size() + 2 * pad);
    for (size_t i = 0; i < pad; ++i) {
        const size_t src = std::min(i + 1, audio.size() - 1);
        ext[pad - 1 - i] = 2.0 * audio[0] - audio[src];
        const size_t rsrc = audio.size() > i + 1 ? audio.size() - 2 - i : 0;
        ext[pad + audio.size() + i] = 2.0 * audio.back() - audio[rsrc];
    }
    for (size_t i = 0; i < audio.size(); ++i) ext[pad + i] = audio[i];

    iir_filter(b, a, ext, ext.front());
    std::reverse(ext.begin(), ext.end());
    iir_filter(b, a, ext, ext.front());
    std::reverse(ext.begin(), ext.end());

    std::vector<float> result(audio.size());
    for (size_t i = 0; i < result.size(); ++i) result[i] = static_cast<float>(ext[pad + i]);
    return result;
}

void RVCInferencer::limit_peak(std::vector<float>& audio, float ceiling) {
    float peak = 0.0f;
    for (float sample : audio) peak = std::max(peak, std::fabs(sample));
    if (peak > ceiling) {
        const float scale = ceiling / peak;
        for (float& sample : audio) sample *= scale;
    }
}

// 50 Hz HuBERT 帧 t 对应生成器帧 2t 和 2t+1；右缘不足时重复末帧。
std::vector<float> RVCInferencer::upsample_features(
    const std::vector<float>& source, size_t frames, size_t emb_dim, size_t start
) {
    if (source.empty() || emb_dim == 0 || frames == 0) return {};
    const size_t last = source.size() / emb_dim - 1;
    std::vector<float> out(frames * emb_dim);
    for (size_t t = 0; t < frames; ++t) {
        const size_t src = std::min((start + t) / kHubertFeatureDuplication, last);
        std::copy_n(source.data() + src * emb_dim, emb_dim, out.data() + t * emb_dim);
    }
    return out;
}

std::vector<float> RVCInferencer::compute_rms_curve(
    const float* samples, size_t count, size_t frame_size, size_t hop_size
) {
    const size_t center_pad = frame_size / 2;
    std::vector<float> result;
    result.reserve(count / std::max<size_t>(1, hop_size) + 2);
    for (size_t center = 0; center <= count; center += hop_size) {
        const size_t start = center > center_pad ? center - center_pad : 0;
        const size_t end = std::min(count, center + center_pad);
        const size_t width = std::max<size_t>(1, end - start);
        float sum = 0.0f;
        for (size_t i = start; i < end; ++i) sum += samples[i] * samples[i];
        result.push_back(std::sqrt(sum / static_cast<float>(width)));
    }
    return result;
}

void RVCInferencer::apply_realtime_rms_mix_pre_limit(
    const float* input_16k,
    size_t input_samples,
    std::vector<float>& output,
    uint32_t output_sr,
    float rms_mix_rate
) {
    if (rms_mix_rate >= 1.0f || output.empty() || input_16k == nullptr || input_samples == 0) {
        return;
    }
    // 120 ms 平滑窗、30 ms 步长匹配 300 ms 实时块，吸收声码器群延迟；
    // 静音/底噪区间不反向放大，避免抬高停顿底噪。
    const auto in_rms = compute_rms_curve(input_16k, input_samples, 1920, 480);
    const auto out_rms = compute_rms_curve(output.data(), output.size(), output_sr * 3 / 25, output_sr * 3 / 100);
    const size_t n_grid = std::min(in_rms.size(), out_rms.size());
    if (n_grid == 0) return;
    const float exponent = 1.0f - rms_mix_rate;
    std::vector<float> gains(n_grid, 1.0f);
    for (size_t g = 0; g < n_grid; ++g) {
        const float in_lvl = std::max(in_rms[g], 1e-6f);
        const float out_lvl = std::max(out_rms[g], 1e-6f);
        float gain = std::min(std::pow(in_lvl / out_lvl, exponent), 4.0f);
        if (in_rms[g] < 0.005f) {
            gain = std::min(gain, 1.0f);
        }
        gains[g] = gain;
    }
    for (size_t i = 0; i < output.size(); ++i) {
        const float pos = (static_cast<float>(i) + 0.5f)
            * static_cast<float>(n_grid) / static_cast<float>(output.size()) - 0.5f;
        const float clamped = std::clamp(pos, 0.0f, static_cast<float>(n_grid - 1));
        const size_t left = static_cast<size_t>(clamped);
        const size_t right = std::min(left + 1, n_grid - 1);
        const float frac = clamped - static_cast<float>(left);
        output[i] *= gains[left] * (1.0f - frac) + gains[right] * frac;
    }
}

void RVCInferencer::apply_realtime_rms_mix_and_limit(
    const float* input_16k,
    size_t input_samples,
    std::vector<float>& output,
    uint32_t output_sr,
    float rms_mix_rate
) {
    apply_realtime_rms_mix_pre_limit(input_16k, input_samples, output, output_sr, rms_mix_rate);
    limit_peak(output, kOutputPeak);
}

std::vector<float> RVCInferencer::synthesize_calibration_audio(
    RVCModel& model,
    const std::vector<float>& feats_100hz,
    const std::vector<float>& pitchf_100hz,
    const std::vector<int64_t>& pitch_100hz
) {
    if (!model.loaded()) {
        throw std::runtime_error("RVC model not loaded");
    }
    const size_t n_frames = pitchf_100hz.size();
    const uint32_t model_sr = model.config().sample_rate;
    const size_t emb_dim = model.config().emb_channels;
    const size_t model_frame_out = model_sr / kRealtimeFeatureFrameRate;
    if (n_frames == 0 || pitch_100hz.size() != n_frames || emb_dim == 0
        || feats_100hz.size() != n_frames * emb_dim || model_frame_out == 0) {
        throw std::invalid_argument("Invalid calibration synthesis inputs");
    }

    const auto typed_input = [](
        IEngine& engine, const char* name, std::vector<int64_t> shape,
        std::vector<float> floats, std::vector<int64_t> int64s
    ) {
        const auto type = engine.input_type(name).value_or(OnnxInput::Type::Float);
        return OnnxInput{
            name, std::move(shape), type, std::move(floats), std::move(int64s)
        };
    };

    std::mt19937 rng(114514);
    std::normal_distribution<float> normal(0.0f, 1.0f);
    std::uniform_real_distribution<float> uniform(0.0f, 1.0f);

    if (model.has_realtime_generator()) {
        const auto geom = derive_realtime_geometry(model_sr);
        auto& front = model.realtime_front_engine();
        auto& decoder = model.realtime_decoder_engine();

        const size_t front_frames = geom.front_frames;
        const size_t skip_head = geom.skip_head;
        const size_t return_frames = geom.return_frames;
        const size_t window_frames = geom.window_samples / kHop16k;
        const size_t overlap_frames = return_frames - window_frames;

        const auto front_feats_shape = front.input_shape("feats");
        if (front_feats_shape.size() != 3 || front_feats_shape[0] != 1
            || front_feats_shape[1] != static_cast<int64_t>(front_frames)
            || front_feats_shape[2] != static_cast<int64_t>(emb_dim)) {
            throw std::runtime_error("Realtime front feats shape mismatch during calibration");
        }
        const auto latent_shape = front.input_shape("latent_noise");
        if (latent_shape.size() != 3 || latent_shape[0] != 1
            || latent_shape[1] <= 0 || latent_shape[2] <= 0) {
            throw std::runtime_error("Realtime front latent_noise shape is invalid");
        }
        const size_t latent_channels = static_cast<size_t>(latent_shape[1]);
        const size_t latent_frames = static_cast<size_t>(latent_shape[2]);

        const auto decoder_z_shape = decoder.input_shape("z");
        if (decoder_z_shape.size() != 3 || decoder_z_shape[0] != 1
            || decoder_z_shape[1] != static_cast<int64_t>(latent_channels)
            || decoder_z_shape[2] != static_cast<int64_t>(return_frames)) {
            throw std::runtime_error("Realtime decoder z shape mismatch during calibration");
        }
        const auto source_shape = decoder.input_shape("source_noise");
        const size_t source_dim = source_shape.size() == 3 && source_shape[2] > 0
            ? static_cast<size_t>(source_shape[2]) : 1;

        const size_t return_samples = return_frames * model_frame_out;
        const size_t overlap_samples = overlap_frames * model_frame_out;
        const size_t target_samples = n_frames * model_frame_out;

        std::vector<float> assembled;
        assembled.reserve(target_samples + return_samples);

        for (size_t out_frame = 0; out_frame < n_frames; out_frame += window_frames) {
            std::vector<float> feats_win(front_frames * emb_dim);
            std::vector<int64_t> pitch_win(front_frames, 1);
            for (size_t i = 0; i < front_frames; ++i) {
                const int64_t g = static_cast<int64_t>(out_frame)
                    - static_cast<int64_t>(skip_head) + static_cast<int64_t>(i);
                const size_t clamped = static_cast<size_t>(
                    std::clamp<int64_t>(g, 0, static_cast<int64_t>(n_frames - 1)));
                std::copy_n(feats_100hz.data() + clamped * emb_dim,
                            emb_dim, feats_win.data() + i * emb_dim);
                if (g >= 0 && g < static_cast<int64_t>(n_frames)) {
                    pitch_win[i] = pitch_100hz[static_cast<size_t>(g)];
                }
            }
            std::vector<float> decoder_pitchf(return_frames, 0.0f);
            for (size_t i = 0; i < return_frames; ++i) {
                const size_t g = out_frame + i;
                if (g < n_frames) {
                    decoder_pitchf[i] = pitchf_100hz[g];
                }
            }

            std::vector<float> latent_noise(latent_channels * latent_frames);
            for (float& v : latent_noise) v = normal(rng);
            std::vector<float> source_phase(source_dim);
            for (float& v : source_phase) v = uniform(rng);
            if (!source_phase.empty()) source_phase.front() = 0.0f;
            std::vector<float> source_noise(return_samples * source_dim);
            for (float& v : source_noise) v = normal(rng);

            std::vector<int64_t> sid_int64 = {model.config().spk_id};
            std::vector<int64_t> p_len_int64 = {static_cast<int64_t>(front_frames)};
            std::vector<float> sid_float = {static_cast<float>(model.config().spk_id)};
            std::vector<float> p_len_float = {static_cast<float>(front_frames)};
            std::vector<float> pitch_float(pitch_win.begin(), pitch_win.end());

            std::vector<OnnxInput> front_inputs;
            front_inputs.reserve(5);
            front_inputs.push_back(typed_input(
                front, "feats",
                {1, static_cast<int64_t>(front_frames), static_cast<int64_t>(emb_dim)},
                std::move(feats_win), {}));
            front_inputs.push_back(typed_input(
                front, "p_len", {1}, std::move(p_len_float), std::move(p_len_int64)));
            front_inputs.push_back(typed_input(
                front, "pitch", {1, static_cast<int64_t>(front_frames)},
                std::move(pitch_float), std::move(pitch_win)));
            front_inputs.push_back(typed_input(
                front, "sid", {1}, sid_float, sid_int64));
            front_inputs.push_back(typed_input(
                front, "latent_noise",
                {1, static_cast<int64_t>(latent_channels), static_cast<int64_t>(latent_frames)},
                std::move(latent_noise), {}));

            std::vector<OnnxInput> decoder_inputs;
            decoder_inputs.reserve(5);
            decoder_inputs.push_back(typed_input(
                decoder, "z",
                {1, static_cast<int64_t>(latent_channels), static_cast<int64_t>(return_frames)},
                {}, {}));
            decoder_inputs.push_back(typed_input(
                decoder, "pitchf", {1, static_cast<int64_t>(return_frames)},
                std::move(decoder_pitchf), {}));
            decoder_inputs.push_back(typed_input(
                decoder, "sid", {1}, std::move(sid_float), std::move(sid_int64)));
            decoder_inputs.push_back(typed_input(
                decoder, "source_phase", {1, 1, static_cast<int64_t>(source_dim)},
                std::move(source_phase), {}));
            decoder_inputs.push_back(typed_input(
                decoder, "source_noise",
                {1, static_cast<int64_t>(return_samples), static_cast<int64_t>(source_dim)},
                std::move(source_noise), {}));

            auto block_out = front.run_chained(
                front_inputs, "z", decoder, decoder_inputs, "z", "audio");
            if (block_out.size() != return_samples) {
                throw std::runtime_error("Realtime decoder output shape is invalid");
            }
            if (out_frame == 0) {
                assembled.insert(assembled.end(), block_out.begin(), block_out.end());
            } else {
                const size_t overlap = std::min(overlap_samples, assembled.size());
                const size_t assembled_at = assembled.size() - overlap;
                for (size_t i = 0; i < overlap; ++i) {
                    const float t = (static_cast<float>(i) + 0.5f)
                        / static_cast<float>(std::max<size_t>(1, overlap));
                    const float w_in = std::sin(0.5f * kPi * t);
                    const float w_out = std::cos(0.5f * kPi * t);
                    assembled[assembled_at + i] =
                        assembled[assembled_at + i] * w_out + block_out[i] * w_in;
                }
                assembled.insert(
                    assembled.end(),
                    block_out.begin() + static_cast<std::ptrdiff_t>(overlap),
                    block_out.end());
            }
        }
        assembled.resize(target_samples, 0.0f);
        return assembled;
    }

    if (!model.has_generator()) {
        throw std::runtime_error("No synthesis engine loaded for calibration");
    }

    auto& gen = model.generator_engine();
    const auto feats_shape = gen.input_shape("feats");
    const auto max_shape = gen.max_input_shape("feats");
    const bool dynamic = feats_shape.size() >= 2 && feats_shape[1] <= 0;
    const size_t max_t = (max_shape.size() >= 2 && max_shape[1] > 0)
        ? static_cast<size_t>(max_shape[1]) : std::numeric_limits<size_t>::max();
    const size_t fixed_t = (!dynamic && feats_shape.size() >= 2 && feats_shape[1] > 0)
        ? static_cast<size_t>(feats_shape[1]) : 0;

    const auto run_offline_chunk = [&](size_t start_frame, size_t T) {
        std::vector<float> feats_chunk(T * emb_dim);
        std::vector<int64_t> pitch_chunk(T, 1);
        std::vector<float> pitchf_chunk(T, 0.0f);
        for (size_t i = 0; i < T; ++i) {
            const size_t g = start_frame + i;
            const size_t clamped = std::min(g, n_frames - 1);
            std::copy_n(feats_100hz.data() + clamped * emb_dim,
                        emb_dim, feats_chunk.data() + i * emb_dim);
            if (g < n_frames) {
                pitch_chunk[i] = pitch_100hz[g];
                pitchf_chunk[i] = pitchf_100hz[g];
            }
        }

        std::vector<int64_t> sid_int64 = {model.config().spk_id};
        std::vector<int64_t> p_len_int64 = {static_cast<int64_t>(T)};
        std::vector<float> sid_float = {static_cast<float>(model.config().spk_id)};
        std::vector<float> p_len_float = {static_cast<float>(T)};
        std::vector<float> pitch_float(pitch_chunk.begin(), pitch_chunk.end());

        std::vector<OnnxInput> inputs;
        inputs.reserve(8);
        inputs.push_back(typed_input(
            gen, "feats", {1, static_cast<int64_t>(T), static_cast<int64_t>(emb_dim)},
            std::move(feats_chunk), {}));
        inputs.push_back(typed_input(
            gen, "p_len", {1}, std::move(p_len_float), std::move(p_len_int64)));
        inputs.push_back(typed_input(
            gen, "pitch", {1, static_cast<int64_t>(T)},
            std::move(pitch_float), std::move(pitch_chunk)));
        inputs.push_back(typed_input(
            gen, "pitchf", {1, static_cast<int64_t>(T)},
            std::move(pitchf_chunk), {}));
        inputs.push_back(typed_input(
            gen, "sid", {1}, std::move(sid_float), std::move(sid_int64)));

        if (gen.input_type("latent_noise").has_value()) {
            const auto latent_model_shape = gen.input_shape("latent_noise");
            const size_t channels = latent_model_shape.size() >= 2
                && latent_model_shape[1] > 0
                ? static_cast<size_t>(latent_model_shape[1]) : 192;
            const auto source_model_shape = gen.input_shape("source_noise");
            const size_t source_dim = source_model_shape.size() >= 3
                && source_model_shape[2] > 0
                ? static_cast<size_t>(source_model_shape[2]) : 1;

            std::vector<float> latent_noise(channels * T);
            for (float& v : latent_noise) v = normal(rng);
            std::vector<float> source_phase(source_dim);
            for (float& v : source_phase) v = uniform(rng);
            if (!source_phase.empty()) source_phase.front() = 0.0f;
            std::vector<float> source_noise(T * model_frame_out * source_dim);
            for (float& v : source_noise) v = normal(rng);

            inputs.push_back(typed_input(
                gen, "latent_noise",
                {1, static_cast<int64_t>(channels), static_cast<int64_t>(T)},
                std::move(latent_noise), {}));
            inputs.push_back(typed_input(
                gen, "source_phase", {1, 1, static_cast<int64_t>(source_dim)},
                std::move(source_phase), {}));
            inputs.push_back(typed_input(
                gen, "source_noise",
                {1, static_cast<int64_t>(T * model_frame_out),
                 static_cast<int64_t>(source_dim)},
                std::move(source_noise), {}));
        }

        auto out = gen.run(inputs, {"audio"});
        const size_t expected = T * model_frame_out;
        if (out.size() < expected) {
            throw std::runtime_error(
                "Offline Generator returned too few audio samples: "
                + std::to_string(out.size()) + " < " + std::to_string(expected));
        }
        out.resize(expected);
        return out;
    };

    const size_t target_samples = n_frames * model_frame_out;
    if ((dynamic && n_frames <= max_t) || (!dynamic && fixed_t == 0)) {
        return run_offline_chunk(0, n_frames);
    }
    if (!dynamic && fixed_t >= n_frames) {
        auto out = run_offline_chunk(0, fixed_t);
        out.resize(target_samples);
        return out;
    }

    const size_t t_win = dynamic ? max_t : fixed_t;
    if (t_win < 2) {
        throw std::runtime_error("Offline Generator window size < 2");
    }
    const size_t crossfade_frames = std::min<size_t>(20, t_win / 4);
    const size_t hop_frames = t_win - crossfade_frames;
    const size_t overlap_samples = crossfade_frames * model_frame_out;

    std::vector<float> assembled;
    assembled.reserve(target_samples + t_win * model_frame_out);
    for (size_t start = 0; start < n_frames; start += hop_frames) {
        auto chunk = run_offline_chunk(start, t_win);
        if (start == 0) {
            assembled.insert(assembled.end(), chunk.begin(), chunk.end());
        } else {
            const size_t overlap = std::min(overlap_samples, assembled.size());
            const size_t assembled_at = assembled.size() - overlap;
            for (size_t i = 0; i < overlap; ++i) {
                const float t = (static_cast<float>(i) + 0.5f)
                    / static_cast<float>(std::max<size_t>(1, overlap));
                const float w_in = std::sin(0.5f * kPi * t);
                const float w_out = std::cos(0.5f * kPi * t);
                assembled[assembled_at + i] =
                    assembled[assembled_at + i] * w_out + chunk[i] * w_in;
            }
            assembled.insert(
                assembled.end(),
                chunk.begin() + static_cast<std::ptrdiff_t>(overlap),
                chunk.end());
        }
    }
    assembled.resize(target_samples, 0.0f);
    return assembled;
}

void RVCInferencer::push_realtime_pitch_cache(
    const std::vector<int64_t>& new_pitch,
    const std::vector<float>& new_pitchf,
    size_t shift
) {
    if (shift >= realtime_pitch_cache_.size()) {
        std::fill(realtime_pitch_cache_.begin(), realtime_pitch_cache_.end(), 0);
        std::fill(realtime_pitchf_cache_.begin(), realtime_pitchf_cache_.end(), 0.0f);
    } else {
        std::move(
            realtime_pitch_cache_.begin() + static_cast<std::ptrdiff_t>(shift),
            realtime_pitch_cache_.end(), realtime_pitch_cache_.begin()
        );
        std::fill(
            realtime_pitch_cache_.end() - static_cast<std::ptrdiff_t>(shift),
            realtime_pitch_cache_.end(), 0
        );
        std::move(
            realtime_pitchf_cache_.begin() + static_cast<std::ptrdiff_t>(shift),
            realtime_pitchf_cache_.end(), realtime_pitchf_cache_.begin()
        );
        std::fill(
            realtime_pitchf_cache_.end() - static_cast<std::ptrdiff_t>(shift),
            realtime_pitchf_cache_.end(), 0.0f
        );
    }

    if (new_pitch.empty()) {
        return;
    }
    // Upstream recomputes four overlap frames and drops three left-edge plus
    // one right-edge RMVPE frames before updating its persistent pitch cache.
    const size_t fresh_count = std::min(
        new_pitch.size() - kRmvpeTrimmedFrames, realtime_pitch_cache_.size()
    );
    const size_t fresh_source = new_pitch.size() - fresh_count - kRmvpeRightEdgeFrames;
    const size_t fresh_target = realtime_pitch_cache_.size() - fresh_count;
    std::copy_n(
        new_pitch.begin() + static_cast<std::ptrdiff_t>(fresh_source),
        fresh_count,
        realtime_pitch_cache_.begin() + static_cast<std::ptrdiff_t>(fresh_target)
    );
    std::copy_n(
        new_pitchf.begin() + static_cast<std::ptrdiff_t>(fresh_source),
        fresh_count,
        realtime_pitchf_cache_.begin() + static_cast<std::ptrdiff_t>(fresh_target)
    );
}

void RVCInferencer::push_realtime_intent_cache(
    const float* audio_16k,
    size_t audio_size,
    const std::vector<float>& new_pitchf,
    size_t shift
) {
    // 滑动与清零语义镜像 push_realtime_pitch_cache。
    if (shift >= realtime_intent_cache_.size()) {
        std::fill(
            realtime_intent_cache_.begin(), realtime_intent_cache_.end(),
            std::array<float, 4>{0.0f, 0.0f, 0.0f, 0.0f});
        intent_state_.reset();
    } else {
        std::move(
            realtime_intent_cache_.begin() + static_cast<std::ptrdiff_t>(shift),
            realtime_intent_cache_.end(), realtime_intent_cache_.begin()
        );
        std::fill(
            realtime_intent_cache_.end() - static_cast<std::ptrdiff_t>(shift),
            realtime_intent_cache_.end(), std::array<float, 4>{0.0f, 0.0f, 0.0f, 0.0f});
    }
    if (new_pitchf.empty()) return;  // 静音跳过没有音频，EMA 不推进。
    // 音高可重写重叠区，意图 EMA 只消费新进入窗内的帧。两者右缘一致。
    const size_t source = new_pitchf.size() - shift - kRmvpeRightEdgeFrames;
    const size_t win_frames = audio_size / kRealtimeFeatureHop;
    const size_t target = realtime_intent_cache_.size() - shift;
    for (size_t j = 0; j < shift; ++j) {
        const size_t end_offset = (win_frames - shift + j) * kRealtimeFeatureHop;
        realtime_intent_cache_[target + j] = intent_state_.compute_frame(
            audio_16k, audio_size, end_offset, new_pitchf[source + j]);
    }
}

std::vector<float> RVCInferencer::infer(
    const std::vector<float>& audio, const std::atomic<bool>* cancelled
) {
    check_cancelled(cancelled);
    if (!model_->loaded()) {
        throw std::runtime_error("RVC model not loaded");
    }
    if (!model_->has_generator()) {
        throw std::runtime_error("Offline Generator engine not loaded");
    }

    const SessionParams params = snapshot_params();
    const bool sculptor_active = !params.manual_params && model_->has_sculptor();
    const auto profile_start = profile::Clock::now();
    std::vector<float> audio_16k;
    if (input_sample_rate_ != 16000) {
        audio_16k = resample(audio, input_sample_rate_, 16000);
    } else {
        audio_16k = audio;
    }
    if (audio_16k.empty()) return {};
    peak_normalize(audio_16k, 0.95f);
    audio_16k = highpass_48hz(audio_16k);
    const auto profile_preprocessed = profile::Clock::now();

    // 输入时长对应的采样数；帧率固定 100 Hz。
    const auto samples_for = [](size_t input_samples, uint32_t rate) {
        return input_samples * rate / 16000;
    };
    const uint32_t model_sr = model_->config().sample_rate;
    const size_t emb_dim = model_->config().emb_channels;
    const size_t pad_out = samples_for(kPad16k, model_sr);
    const size_t expected = samples_for(audio_16k.size(), model_sr);
    const size_t real_frames = 1 + (audio_16k.size() - 1) / kHop16k;
    std::vector<float> sculpted_feats;
    std::vector<float> gain_db;
    const auto finalize_output = [&](std::vector<float> converted) {
        if (sculptor_active) {
            apply_sculptor_gain(converted, gain_db, model_sr);
        } else if (params.manual_params) {
            converted = apply_rms_mix(audio_16k, std::move(converted), params);
        }
        if (model_sr != output_sample_rate_) {
            converted = resample(converted, model_sr, output_sample_rate_);
        }
        limit_peak(converted, kOutputPeak);
        // 文件输出样本数由输入时长决定，不随引擎或卷积边缘损耗变化。
        converted.resize(samples_for(audio_16k.size(), output_sample_rate_), 0.0f);
        return converted;
    };

    size_t generator_frames = kGeneratorFrames;
    const auto generator_shape = model_->generator_engine().input_shape("feats");
    const bool dynamic_generator = generator_shape.size() >= 2
        && generator_shape[1] <= 0;
    if (generator_shape.size() >= 2 && generator_shape[1] > 0) {
        generator_frames = static_cast<size_t>(generator_shape[1]);
    }

    const auto padded = reflect_pad(audio_16k, kPad16k);
    const auto profile_padded = profile::Clock::now();
    const size_t full_frames = padded.size() / kHop16k;
    check_cancelled(cancelled);
    const auto f0_full = feature_extractor_->extract_f0(padded, 16000, params.f0_method);
    check_cancelled(cancelled);
    const auto profile_f0 = profile::Clock::now();
    const size_t pitch_frames = std::max(f0_full.size(), full_frames + 1);
    std::vector<int64_t> pitch_full;
    std::vector<float> pitchf_full;
    if (!sculptor_active) {
        std::tie(pitch_full, pitchf_full) = f0_to_pitch(
            f0_full, params.manual_params ? params.pitch_shift : 0, pitch_frames);
    }
    const auto profile_pitch = profile::Clock::now();

    const auto shape_file = [&](std::vector<float> features) {
        IntentSignalState state;
        std::vector<IntentFrame> intent(real_frames);
        auto f0 = slice_or_pad(f0_full, kPadFrames, real_frames);
        for (size_t t = 0; t < real_frames; ++t) {
            if (t % kSculptorHopFrames == 0) check_cancelled(cancelled);
            // RMVPE 帧取自真实区间；能量和 EMA 从未填充音频的第 0 帧起算。
            intent[t] = state.compute_frame(audio_16k.data(), audio_16k.size(), t * kHop16k, f0[t]);
        }
        gain_db.resize(real_frames);
        apply_offline_sculptor(*model_, features, intent, f0, gain_db, cancelled);
        gain_db = smooth_sculptor_gain(gain_db);
        auto [pitch, pitchf] = f0_to_pitch(f0, 0, real_frames, /*interpolate_unvoiced=*/false);
        pitch_full.resize(pitch_frames);
        pitchf_full.resize(pitch_frames);
        for (size_t t = 0; t < pitch_frames; ++t) {
            const size_t src = edge_frame(int64_t(t) - int64_t(kPadFrames), real_frames);
            pitch_full[t] = pitch[src];
            pitchf_full[t] = pitchf[src];
        }
        sculpted_feats = std::move(features);
    };
    const auto generate_shaped = [&](std::vector<float> pitchf, std::vector<int64_t> pitch,
                                     int64_t start, bool absolute_noise = false,
                                     double cycles = 0.0) {
        std::vector<float> features(pitch.size() * emb_dim);
        for (size_t t = 0; t < pitch.size(); ++t) {
            // 与 pitch 取同一帧轴；生成器上下文只延拓边界，不再推进塑形器。
            const size_t src = edge_frame(start + int64_t(t) - int64_t(kPadFrames), real_frames);
            std::copy_n(sculpted_feats.data() + src * emb_dim, emb_dim, features.data() + t * emb_dim);
        }
        return synthesize_window(std::move(features), std::move(pitchf), std::move(pitch),
                                 cancelled, absolute_noise, start, cycles);
    };
    const auto shape_and_generate = [&](const std::vector<float>& input, size_t input_pad,
                                        size_t frames) {
        const auto feats = extract_file_features(input, cancelled);
        const size_t leading = input_pad / kHop16k;
        const size_t start = kPadFrames - leading;
        shape_file(upsample_features(feats, real_frames, emb_dim, leading));
        if (dynamic_generator) frames = kHubertFeatureDuplication * (feats.size() / emb_dim);
        return generate_shaped(slice_with_edge_extend(pitchf_full, start, frames),
            slice_with_edge_extend(pitch_full, start, frames), start);
    };
    const auto trim_real_audio = [&](std::vector<float>& audio_out) {
        const size_t head = std::min(pad_out, audio_out.size());
        audio_out.erase(audio_out.begin(), audio_out.begin() + head);
        audio_out.resize(expected, 0.0f);
    };
    const auto crop_padding = [](std::vector<float>& audio_out, size_t padding) {
        if (audio_out.size() > 2 * padding) {
            audio_out.resize(audio_out.size() - padding);
            audio_out.erase(audio_out.begin(), audio_out.begin() + padding);
        }
    };

    const auto maximum_shape = model_->generator_engine().max_input_shape("feats");
    const bool full_shape_supported = maximum_shape.size() < 2 || maximum_shape[1] <= 0
        || full_frames <= static_cast<size_t>(maximum_shape[1]);
    if (dynamic_generator && !full_shape_supported) {
        // 超出整段 profile 时用引擎允许的最大 T，窗长由 T 反推
        //（offline_window_geometry），不再固定 398 或 10 s。
        generator_frames = static_cast<size_t>(maximum_shape[1]);
    }

    // 生成器帧数 = 2×HuBERT 帧数，奇数 T 会使窗输入少产一帧，特征以末帧重复
    // 顶替造成帧数失配。入口拒绝，避免静默降级。
    if (generator_frames % 2 != 0) {
        throw std::invalid_argument("Generator frame count must be even");
    }

    // The correctness-first dynamic contract follows the original RVC path:
    // one reflect-padded prefix enters HuBERT and one Generator invocation.
    // Static engines retain the legacy fixed-window behavior below.
    if (dynamic_generator && full_shape_supported) {
        auto converted = sculptor_active ? shape_and_generate(padded, kPad16k, 0)
            : infer_window(padded, pitchf_full, pitch_full, params, cancelled);
        if (sculptor_active) {
            // HuBERT 卷积边缘损耗在右侧；按时间轴保留真实区间，不多裁正文。
            trim_real_audio(converted);
        } else {
            crop_padding(converted, pad_out);
            converted.resize(expected, 0.0f);
        }
        converted = finalize_output(std::move(converted));
        if (profile::enabled()) {
            const auto profile_done = profile::Clock::now();
            spdlog::info(
                "[profile][infer] input={} padded={} preprocess={:.3f}ms pad={:.3f}ms "
                "f0={:.3f}ms pitch={:.3f}ms hubert_generator_post={:.3f}ms total={:.3f}ms",
                audio.size(), padded.size(),
                profile::elapsed_ms(profile_start, profile_preprocessed),
                profile::elapsed_ms(profile_preprocessed, profile_padded),
                profile::elapsed_ms(profile_padded, profile_f0),
                profile::elapsed_ms(profile_f0, profile_pitch),
                profile::elapsed_ms(profile_pitch, profile_done),
                profile::elapsed_ms(profile_start, profile_done));
        }
        return converted;
    }

    // A statically exported full-length Generator can follow the Golden
    // pipeline directly. This avoids changing the model's sequence semantics
    // through 2-second chunking when a matching fixed-length export exists.
    // 按引擎形状选整段路径：输入帧数落在引擎容量加补帧余量内即可，特征由
    // synthesize_window 补/裁到引擎帧数；不要求与输入帧数严格相等。
    if (!dynamic_generator && generator_frames != kGeneratorFrames && full_frames >= generator_frames
        && full_frames <= generator_frames + kFullLengthFrameSlack
        && (!sculptor_active || generator_frames >= kPadFrames + real_frames)) {
        auto converted = sculptor_active ? shape_and_generate(padded, kPad16k, generator_frames)
            : infer_window(padded, pitchf_full, pitch_full, params, cancelled);
        if (sculptor_active) trim_real_audio(converted);
        else crop_padding(converted, pad_out);
        return finalize_output(std::move(converted));
    }

    // 分窗/单窗内层几何：窗长由 HuBERT 帧数反推，pad 按 T/398 缩放并封顶。
    const auto geometry = offline_window_geometry(generator_frames, model_sr);
    const size_t pad_16k = geometry.pad_16k;
    const size_t win_16k = geometry.win_16k;
    const size_t window_input = geometry.window_input;
    const size_t pad_tgt = geometry.pad_tgt;
    const size_t window_out = geometry.window_out;
    const size_t crossfade_out = geometry.crossfade_out;
    const size_t hop_in = geometry.hop_in;

    if (audio_16k.size() <= win_16k) {
        // Golden-aligned: feed the reflect-padded window to HuBERT (matching
        // RVC pipeline.vc which pads by t_pad before HuBERT) and run the
        // generator at the engine's native T. Crop by pad_tgt each side like
        // RVC's [t_pad_tgt:-t_pad_tgt], then pad to the block contract so the
        // streaming pipeline's out_block_/emit_out_ assumptions hold.
        const size_t T = generator_frames;
        // F0 按外层 kPad16k 提取，单窗内层 pad 缩到 pad_16k，音高索引补两者
        // 之差对齐（T=398 时差 0，与旧行为逐位一致）。
        const size_t pitch_offset = (kPad16k - pad_16k) / kHop16k;
        auto hubert_input = reflect_pad(audio_16k, pad_16k);
        std::vector<float> converted;
        if (sculptor_active) {
            converted = shape_and_generate(hubert_input, pad_16k, T);
        } else {
            auto pitchf = slice_or_pad(pitchf_full, pitch_offset, T);
            std::vector<int64_t> pitch(T, 1);
            for (size_t t = 0; t < T; ++t) {
                pitch[t] = pitch_full[std::min(pitch_offset + t, pitch_full.size() - 1)];
            }
            converted = infer_window(hubert_input, pitchf, pitch, params, cancelled);
        }
        crop_padding(converted, pad_tgt);
        converted.resize(window_out, 0.0f);
        return finalize_output(std::move(converted));
    }

    const auto window_audio = [&](size_t start) {
        return slice_with_edge_reflect(padded, int64_t(start) - int64_t(pad_16k), window_input);
    };
    if (sculptor_active) {
        // 用已有 HuBERT 窗聚合真实特征。一帧只归属一个窗；生成器重叠区
        // 随后读取相同的塑形结果，F0 相位与增益包络不在窗边界重启。
        std::vector<float> features;
        features.reserve(real_frames * emb_dim);
        size_t first = kPadFrames;
        const size_t end = first + real_frames;
        for (size_t start = 0; first < end; start += hop_in) {
            const size_t stop = std::min(end, (start + hop_in) / kHop16k);
            if (stop <= first) continue;
            const auto feats = extract_file_features(window_audio(start), cancelled);
            const size_t local = first - start / kHop16k + pad_16k / kHop16k;
            auto part = upsample_features(feats, stop - first, emb_dim, local);
            features.insert(features.end(), part.begin(), part.end());
            first = stop;
        }
        shape_file(std::move(features));
    }

    // 分窗的 source_phase 需要从整段起点累计的 F0 周期，避免每窗从 0 重新起相。
    std::vector<double> pitch_cycles(pitchf_full.size() + 1, 0.0);
    for (size_t i = 0; i < pitchf_full.size(); ++i) {
        pitch_cycles[i + 1] = pitch_cycles[i]
            + static_cast<double>(pitchf_full[i]) * kF0FrameSeconds;
    }

    std::vector<float> assembled;
    assembled.reserve((padded.size() * model_sr / 16000) + window_out);
    size_t windows = 0;
    for (size_t start = 0; start < padded.size(); start += hop_in) {
        check_cancelled(cancelled);
        // 内窗用整段里的真实相邻音频当上下文；只有越过整段首尾时才
        // 反射。RVC 的 Golden 路径也是对整段 pad 后按块切，而不是
        // 对每个块单独做 reflect。最后一个窗为保证定长会越过整段
        // pad 末尾，越界部分仍是反射；Golden 在最后一块会截断。
        // 音高从输入上下文起点开始切，而不是主窗起点；否则整个窗的
        // pitch 会比音频晚 pad，表现为跑调、电音。
        const int64_t pitch_start =
            (static_cast<int64_t>(start) - static_cast<int64_t>(pad_16k))
            / static_cast<int64_t>(kHop16k);
        auto pitchf = sculptor_active ? slice_with_edge_extend(pitchf_full, pitch_start, generator_frames)
            : slice_with_edge_reflect(pitchf_full, pitch_start, generator_frames);
        auto pitch = sculptor_active ? slice_with_edge_extend(pitch_full, pitch_start, generator_frames)
            : slice_with_edge_reflect(pitch_full, pitch_start, generator_frames);
        // 噪声/相位按绝对帧索引对齐：第 0 窗 pitch_start<0（上下文起点在整段
        // 起点之前），不夹到 0，否则首缝与下一窗噪声/相位错网格（金属感）。
        // absolute_cycles 为整段起点到上下文起点的累计周期；pitch_start<0 时
        // 取左 pad 周期的负值，与反射音频的音高一致。
        double absolute_cycles;
        if (pitch_start >= 0) {
            absolute_cycles = pitch_cycles[static_cast<size_t>(pitch_start)];
        } else {
            // 第 0 窗上下文起点在整段起点之前；左 pad 周期取负抵消本地 cumsum。
            // left_frames = pad_16k/160 ≤ 100 < T = pitchf.size()，无需边界守卫。
            const size_t left_frames = static_cast<size_t>(-pitch_start);
            double left_cycles = 0.0;
            for (size_t i = 0; i < left_frames; ++i) {
                left_cycles += static_cast<double>(pitchf[i]) * kF0FrameSeconds;
            }
            absolute_cycles = -left_cycles;
        }
        auto converted = sculptor_active
            ? generate_shaped(std::move(pitchf), std::move(pitch), pitch_start, true, absolute_cycles)
            : infer_window(window_audio(start), pitchf, pitch, params, cancelled,
                           true, pitch_start, absolute_cycles);
        crop_padding(converted, pad_tgt);
        if (windows == 0) {
            assembled.insert(assembled.end(), converted.begin(),
                             converted.begin() + static_cast<std::ptrdiff_t>(std::min(converted.size(), window_out)));
        } else {
            const size_t overlap = std::min(crossfade_out, assembled.size());
            const size_t assembled_at = assembled.size() - overlap;
            for (size_t i = 0; i < overlap; ++i) {
                const float t = (static_cast<float>(i) + 0.5f)
                    / static_cast<float>(std::max(size_t{1}, overlap));
                const float w_in = std::sin(0.5f * kPi * t);
                const float w_out = std::cos(0.5f * kPi * t);
                assembled[assembled_at + i] = assembled[assembled_at + i] * w_out + converted[i] * w_in;
            }
            assembled.insert(assembled.end(),
                             converted.begin() + static_cast<std::ptrdiff_t>(overlap),
                             converted.begin() + static_cast<std::ptrdiff_t>(window_out));
        }
        ++windows;
        if (start + win_16k >= padded.size()) break;
    }

    if (assembled.size() > pad_out) {
        assembled.erase(assembled.begin(), assembled.begin() + static_cast<std::ptrdiff_t>(pad_out));
    }
    if (assembled.size() > expected) assembled.resize(expected);
    return finalize_output(std::move(assembled));
}

std::vector<float> RVCInferencer::infer_realtime(
    const std::vector<float>& audio,
    const RvcRealtimeRequest& request
) {
    if (!model_->loaded() || !model_->has_realtime_generator()) {
        throw std::runtime_error("Realtime Generator engines not loaded");
    }
    if (input_sample_rate_ != kRealtimeInputSampleRate
        || !is_supported_realtime_sample_rate(model_->config().sample_rate)
        || request.block_samples_16k == 0
        || request.block_samples_16k % kHop16k != 0
        || request.block_samples_16k > audio.size()
        || request.return_frames == 0
        || audio.size() % kHop16k != 0) {
        throw std::invalid_argument("Unsupported realtime RVC contract");
    }

    const SessionParams params = snapshot_params();
    const bool has_sculptor = model_->has_sculptor();
    const bool sculptor_active = !params.manual_params && has_sculptor;
    const auto profile_start = profile::Clock::now();
    const size_t frames = audio.size() / kHop16k;
    if (frames > realtime_pitch_cache_.size()) {
        throw std::invalid_argument("Realtime pitch cache is smaller than analysis input");
    }
    if (request.skip_head_frames + request.return_frames != frames) {
        throw std::invalid_argument("Realtime RVC skip/return frames do not cover input");
    }

    auto& front = model_->realtime_front_engine();
    auto& decoder = model_->realtime_decoder_engine();
    const auto front_feats_shape = front.input_shape("feats");
    if (front_feats_shape.size() != 3 || front_feats_shape[0] != 1
        || front_feats_shape[1] != static_cast<int64_t>(frames)
        || front_feats_shape[2] != static_cast<int64_t>(model_->config().emb_channels)) {
        throw std::invalid_argument("Realtime Generator front shape does not match request");
    }

    const char* parallel_setting = std::getenv("MOZART_RVC_PARALLEL_FEATURES");
    const bool parallel = !parallel_setting || std::string(parallel_setting) != "0";
    // F0 与 HuBERT 只读取音频。future 析构在异常路径中等待，保护输入寿命。
    std::future<std::vector<float>> feature_task;
    if (parallel) {
        feature_task = std::async(std::launch::async, [&] {
            return feature_extractor_->extract_features_realtime(audio, 16000);
        });
    }

    const size_t f0_samples = realtime_rmvpe_audio_samples(request.block_samples_16k);
    if (f0_samples > audio.size()) {
        throw std::invalid_argument("Realtime F0 window exceeds analysis input");
    }
    const std::vector<float> f0_audio(
        audio.end() - static_cast<std::ptrdiff_t>(f0_samples), audio.end()
    );
    const auto f0 = feature_extractor_->extract_f0_realtime(
        f0_audio, 16000, params.f0_method);
    const size_t shift = request.block_samples_16k / kHop16k;
    if (f0.size() < shift + kRmvpeTrimmedFrames) {
        throw std::runtime_error("Realtime F0 extractor returned too few frames");
    }
    // 缓存保存未移调的音高，切换模式时整窗使用同一快照。
    auto [new_pitch, new_pitchf] = f0_to_pitch(f0, 0, f0.size(), /*interpolate_unvoiced=*/false);
    push_realtime_pitch_cache(new_pitch, new_pitchf, shift);
    if (has_sculptor) {
        // 手动模式只旁路引擎；继续推进原始意图，切回塑形无需冷启动。
        push_realtime_intent_cache(audio.data(), audio.size(), new_pitchf, shift);
    }
    std::vector<int64_t> pitch(
        realtime_pitch_cache_.end() - static_cast<std::ptrdiff_t>(frames),
        realtime_pitch_cache_.end()
    );
    std::vector<float> pitchf(
        realtime_pitchf_cache_.end() - static_cast<std::ptrdiff_t>(frames),
        realtime_pitchf_cache_.end()
    );
    const auto profile_f0 = profile::Clock::now();

    auto feats = parallel ? feature_task.get()
                          : feature_extractor_->extract_features_realtime(audio, 16000);
    const uint32_t emb_dim = model_->config().emb_channels;
    if (feats.empty() || feats.size() % emb_dim != 0) {
        throw std::runtime_error("Realtime HuBERT feature shape is invalid");
    }
    if (params.manual_params && params.pitch_shift != 0) {
        auto [shifted_pitch, shifted_pitchf] = f0_to_pitch(
            pitchf, params.pitch_shift, frames, /*interpolate_unvoiced=*/false);
        for (size_t t = 0; t < frames; ++t) {
            if (pitchf[t] > 0.0f) pitch[t] = shifted_pitch[t];
        }
        pitchf = std::move(shifted_pitchf);
    }
    const size_t feature_frames = feats.size() / emb_dim;
    const size_t index_start = std::min(request.skip_head_frames / kHubertFeatureDuplication, feature_frames);
    std::vector<float> unindexed_tail;
    if (params.manual_params && params.index_rate > 0.0f && model_->index().loaded()) {
        std::vector<float> tail(
            feats.begin() + static_cast<std::ptrdiff_t>(index_start * emb_dim),
            feats.end()
        );
        if (!tail.empty()) {
            model_->index().set_nprobe(static_cast<uint32_t>(params.index_nprobe));
            auto indexed = model_->index().search(tail, emb_dim, params.index_rate);
            if (params.protect < 0.5f) {
                unindexed_tail = std::move(tail);
            }
            std::copy(
                indexed.begin(), indexed.end(),
                feats.begin() + static_cast<std::ptrdiff_t>(index_start * emb_dim)
            );
        }
    }
    auto resized_feats = upsample_features(feats, frames, emb_dim);
    apply_realtime_protect(resized_feats, unindexed_tail, pitchf,
        request.skip_head_frames, index_start, feature_frames, emb_dim, params.protect);
    const auto profile_hubert = profile::Clock::now();

    std::vector<float> sculptor_gain_db;
    if (sculptor_active) {
        SculptorWindow sculptor(*model_, frames);
        const auto intent = std::span(realtime_intent_cache_).last(frames);
        for (size_t t = 0; t < frames; ++t) {
            sculptor.set_frame(t, resized_feats.data() + t * emb_dim, intent[t]);
        }
        std::vector<float> f0_l2(frames);
        sculptor_gain_db.resize(frames);
        sculptor.run(0, resized_feats, f0_l2, sculptor_gain_db);
        sculptor_gain_db = smooth_sculptor_gain(sculptor_gain_db);
        std::tie(pitch, pitchf) = f0_to_pitch(f0_l2, 0, frames, /*interpolate_unvoiced=*/false);
    }

    const auto latent_shape = front.input_shape("latent_noise");
    if (latent_shape.size() != 3 || latent_shape[0] != 1
        || latent_shape[1] <= 0 || latent_shape[2] <= 0) {
        throw std::runtime_error("Realtime front latent-noise shape is invalid");
    }
    const size_t latent_channels = static_cast<size_t>(latent_shape[1]);
    const size_t latent_frames = static_cast<size_t>(latent_shape[2]);
    std::normal_distribution<float> normal(0.0f, 1.0f);
    std::uniform_real_distribution<float> uniform(0.0f, 1.0f);
    std::vector<float> latent_noise(latent_channels * latent_frames);
    for (float& value : latent_noise) value = normal(realtime_random_);
    std::vector<float> decoder_pitchf(request.return_frames, 0.0f);
    std::copy_n(
        pitchf.begin() + static_cast<std::ptrdiff_t>(request.skip_head_frames),
        request.return_frames, decoder_pitchf.begin()
    );
    const auto source_shape = decoder.input_shape("source_noise");
    const size_t source_dim = source_shape.size() == 3 && source_shape[2] > 0
        ? static_cast<size_t>(source_shape[2]) : 1;
    const size_t output_per_frame = model_->config().sample_rate / 100;
    std::vector<float> source_phase(source_dim);
    for (float& value : source_phase) value = uniform(realtime_random_);
    if (!source_phase.empty()) source_phase.front() = 0.0f;
    std::vector<float> source_noise(
        request.return_frames * output_per_frame * source_dim
    );
    for (float& value : source_noise) value = normal(realtime_random_);

    std::vector<int64_t> sid_int64 = {model_->config().spk_id};
    std::vector<int64_t> p_len_int64 = {static_cast<int64_t>(frames)};
    std::vector<float> sid_float = {static_cast<float>(model_->config().spk_id)};
    std::vector<float> p_len_float = {static_cast<float>(frames)};
    std::vector<float> pitch_float(pitch.begin(), pitch.end());
    const auto typed_input = [](
        IEngine& engine, const char* name, std::vector<int64_t> shape,
        std::vector<float> floats, std::vector<int64_t> int64s
    ) {
        const auto type = engine.input_type(name).value_or(OnnxInput::Type::Float);
        return OnnxInput{
            name, std::move(shape), type, std::move(floats), std::move(int64s)
        };
    };
    std::vector<OnnxInput> front_inputs;
    front_inputs.reserve(5);
    front_inputs.push_back(typed_input(
        front, "feats", {1, static_cast<int64_t>(frames), static_cast<int64_t>(emb_dim)},
        std::move(resized_feats), {}
    ));
    front_inputs.push_back(typed_input(
        front, "p_len", {1}, std::move(p_len_float), std::move(p_len_int64)
    ));
    front_inputs.push_back(typed_input(
        front, "pitch", {1, static_cast<int64_t>(frames)},
        std::move(pitch_float), std::move(pitch)
    ));
    front_inputs.push_back(typed_input(
        front, "sid", {1}, sid_float, sid_int64
    ));
    front_inputs.push_back(typed_input(
        front, "latent_noise",
        {1, static_cast<int64_t>(latent_channels), static_cast<int64_t>(latent_frames)},
        std::move(latent_noise), {}
    ));

    std::vector<OnnxInput> decoder_inputs;
    decoder_inputs.reserve(5);
    decoder_inputs.push_back(typed_input(
        decoder, "z",
        {1, static_cast<int64_t>(latent_channels), static_cast<int64_t>(request.return_frames)},
        {}, {}
    ));
    decoder_inputs.push_back(typed_input(
        decoder, "pitchf", {1, static_cast<int64_t>(request.return_frames)},
        std::move(decoder_pitchf), {}
    ));
    decoder_inputs.push_back(typed_input(
        decoder, "sid", {1}, std::move(sid_float), std::move(sid_int64)
    ));
    decoder_inputs.push_back(typed_input(
        decoder, "source_phase", {1, 1, static_cast<int64_t>(source_dim)},
        std::move(source_phase), {}
    ));
    decoder_inputs.push_back(typed_input(
        decoder, "source_noise",
        {1, static_cast<int64_t>(request.return_frames * output_per_frame),
         static_cast<int64_t>(source_dim)},
        std::move(source_noise), {}
    ));
    const auto profile_prepared = profile::Clock::now();
    auto output = front.run_chained(front_inputs, "z", decoder, decoder_inputs, "z", "audio");
    if (output.size() != request.output_samples) {
        throw std::runtime_error("Realtime decoder output shape is invalid");
    }
    if (params.manual_params) {
        const size_t start = request.skip_head_frames * kHop16k;
        apply_realtime_rms_mix_and_limit(audio.data() + start, audio.size() - start, output,
            model_->config().sample_rate, params.rms_mix_rate);
    } else {
        if (sculptor_active) {
            apply_sculptor_gain(output, std::span(sculptor_gain_db).subspan(request.skip_head_frames),
                                model_->config().sample_rate);
        }
        limit_peak(output, kOutputPeak);
    }
    if (profile::enabled()) {
        const auto profile_done = profile::Clock::now();
        spdlog::info(
            "[profile][realtime] input={} frames={} f0_with_overlap={:.3f}ms hubert_wait_prepare={:.3f}ms "
            "generator_prepare={:.3f}ms generator={:.3f}ms total={:.3f}ms",
            audio.size(), frames,
            profile::elapsed_ms(profile_start, profile_f0),
            profile::elapsed_ms(profile_f0, profile_hubert),
            profile::elapsed_ms(profile_hubert, profile_prepared),
            profile::elapsed_ms(profile_prepared, profile_done),
            profile::elapsed_ms(profile_start, profile_done)
        );
    }
    return output;
}

std::vector<float> RVCInferencer::extract_file_features(
    const std::vector<float>& audio_16k, const std::atomic<bool>* cancelled
) {
    check_cancelled(cancelled);
    auto feats = feature_extractor_->extract_features(audio_16k, 16000);
    check_cancelled(cancelled);
    if (feats.empty() || feats.size() % model_->config().emb_channels != 0) {
        throw std::runtime_error("File HuBERT feature shape is invalid");
    }
    return feats;
}

std::vector<float> RVCInferencer::infer_window(
    const std::vector<float>& audio_16k,
    const std::vector<float>& pitchf,
    const std::vector<int64_t>& pitch,
    const SessionParams& params,
    const std::atomic<bool>* cancelled,
    bool absolute_noise,
    int64_t absolute_frame_start,
    double absolute_cycles
) {
    const auto profile_start = profile::Clock::now();
    const auto features = extract_file_features(audio_16k, cancelled);
    const auto profile_hubert = profile::Clock::now();
    const auto emb_dim = model_->config().emb_channels;
    const auto shape = model_->generator_engine().input_shape("feats");
    size_t frames = kGeneratorFrames;
    if (shape.size() >= 2) {
        frames = shape[1] > 0 ? static_cast<size_t>(shape[1])
                              : kHubertFeatureDuplication * (features.size() / emb_dim);
    }
    auto pitchf_fixed = slice_or_pad(pitchf, 0, frames);
    std::vector<int64_t> pitch_fixed(frames, 1);
    std::copy_n(pitch.begin(), std::min(frames, pitch.size()), pitch_fixed.begin());
    auto resized = upsample_features(features, frames, emb_dim);
    if (params.manual_params && params.index_rate > 0.0f && model_->index().loaded()) {
        auto indexed = upsample_features(apply_index(features, params), frames, emb_dim);
        for (size_t t = 0; t < frames; ++t) {
            // 文件手动链保留旧口径：无基频帧混回检索前的特征。
            if (pitchf_fixed[t] > 0.0f || params.protect == 0.0f) continue;
            for (size_t c = 0; c < emb_dim; ++c) {
                const size_t i = t * emb_dim + c;
                indexed[i] = indexed[i] * params.protect + resized[i] * (1.0f - params.protect);
            }
        }
        resized = std::move(indexed);
    }
    const auto profile_index = profile::Clock::now();
    auto output = synthesize_window(std::move(resized), std::move(pitchf_fixed),
        std::move(pitch_fixed), cancelled, absolute_noise, absolute_frame_start, absolute_cycles);
    if (profile::enabled()) {
        const auto profile_done = profile::Clock::now();
        spdlog::info(
            "[profile][window] input={} features={} hubert={:.3f}ms feature_copies_index={:.3f}ms "
            "generator={:.3f}ms total={:.3f}ms",
            audio_16k.size(), features.size(),
            profile::elapsed_ms(profile_start, profile_hubert),
            profile::elapsed_ms(profile_hubert, profile_index),
            profile::elapsed_ms(profile_index, profile_done),
            profile::elapsed_ms(profile_start, profile_done));
    }
    return output;
}

std::vector<float> RVCInferencer::resample(
    const std::vector<float>& audio,
    uint32_t src_sr, uint32_t dst_sr
) {
    return resample_audio(audio, src_sr, dst_sr);
}

std::vector<float> RVCInferencer::apply_index(
    const std::vector<float>& feats, const SessionParams& params) {
    model_->index().set_nprobe(static_cast<uint32_t>(params.index_nprobe));
    return model_->index().search(
        feats,
        model_->config().emb_channels,
        params.index_rate
    );
}

std::vector<float> RVCInferencer::synthesize_window(
    std::vector<float> feats,
    std::vector<float> pitchf,
    std::vector<int64_t> pitch,
    const std::atomic<bool>* cancelled,
    bool absolute_noise,
    int64_t absolute_frame_start,
    double absolute_cycles
) {
    check_cancelled(cancelled);
    const auto profile_start = profile::Clock::now();
    const auto emb_dim = model_->config().emb_channels;
    const size_t T = pitch.size();

    std::vector<int64_t> sid_int64 = {model_->config().spk_id};
    std::vector<int64_t> p_len_int64 = {static_cast<int64_t>(T)};
    std::vector<float> sid_float = {static_cast<float>(model_->config().spk_id)};
    std::vector<float> p_len_float = {static_cast<float>(T)};
    std::vector<float> pitch_float(pitch.begin(), pitch.end());

    std::vector<int64_t> feats_shape = {1, static_cast<int64_t>(T),
                                         static_cast<int64_t>(emb_dim)};
    std::vector<int64_t> p_len_shape = {1};
    std::vector<int64_t> pitch_shape = {1, static_cast<int64_t>(T)};
    std::vector<int64_t> pitchf_shape = {1, static_cast<int64_t>(T)};
    std::vector<int64_t> sid_shape = {1};

    const auto typed_input = [&](const char* name, const std::vector<int64_t>& shape,
                                  std::vector<float>&& floats, std::vector<int64_t>&& int64s) {
        const auto type = model_->generator_engine().input_type(name).value_or(OnnxInput::Type::Float);
        return OnnxInput{name, shape, type, std::move(floats), std::move(int64s)};
    };
    std::vector<OnnxInput> inputs;
    inputs.reserve(8);
    inputs.push_back(typed_input(
        "feats", feats_shape, std::move(feats), {}
    ));
    inputs.push_back(typed_input(
        "p_len", p_len_shape, std::move(p_len_float), std::move(p_len_int64)
    ));
    inputs.push_back(typed_input(
        "pitch", pitch_shape, std::move(pitch_float), std::move(pitch)
    ));
    inputs.push_back(typed_input(
        "pitchf", pitchf_shape, std::move(pitchf), {}
    ));
    inputs.push_back(typed_input(
        "sid", sid_shape, std::move(sid_float), std::move(sid_int64)
    ));

    if (model_->generator_engine().input_type("latent_noise")) {
        const auto latent_model_shape =
            model_->generator_engine().input_shape("latent_noise");
        const size_t channels = latent_model_shape.size() >= 2
            && latent_model_shape[1] > 0
            ? static_cast<size_t>(latent_model_shape[1]) : 192;
        const auto source_model_shape =
            model_->generator_engine().input_shape("source_noise");
        const size_t source_dim = source_model_shape.size() >= 3
            && source_model_shape[2] > 0
            ? static_cast<size_t>(source_model_shape[2]) : 1;
        const size_t output_per_frame = model_->config().sample_rate / 100;

        std::vector<float> latent_noise(channels * T);
        std::vector<float> source_phase(source_dim);
        std::vector<float> source_noise(T * output_per_frame * source_dim);
        if (!absolute_noise) {
            // 整段路径保持原来的固定种子序列。
            std::mt19937 random(114514);
            std::normal_distribution<float> normal(0.0f, 1.0f);
            std::uniform_real_distribution<float> uniform(0.0f, 1.0f);
            for (float& value : latent_noise) value = normal(random);
            for (float& value : source_phase) value = uniform(random);
            source_phase.front() = 0.0f;
            for (float& value : source_noise) value = normal(random);
        } else {
            // 分窗路径按绝对帧/样本索引键噪声：重叠区绝对索引≥0，跨窗同键。
            // 第 0 窗左 pad 绝对索引<0，wrap 成 uint64 仍确定（该区被裁剪）。
            // source_phase 用累计 F0 周期补偿本地 cumsum 的相位起点。
            auto excitation = build_absolute_excitation(
                channels, T, absolute_frame_start,
                T, absolute_frame_start,
                output_per_frame, source_dim, absolute_cycles
            );
            latent_noise = std::move(excitation.latent_noise);
            source_phase = std::move(excitation.source_phase);
            source_noise = std::move(excitation.source_noise);
        }

        inputs.push_back(typed_input(
            "latent_noise",
            {1, static_cast<int64_t>(channels), static_cast<int64_t>(T)},
            std::move(latent_noise), {}
        ));
        inputs.push_back(typed_input(
            "source_phase", {1, 1, static_cast<int64_t>(source_dim)},
            std::move(source_phase), {}
        ));
        inputs.push_back(typed_input(
            "source_noise",
            {1, static_cast<int64_t>(T * output_per_frame),
             static_cast<int64_t>(source_dim)},
            std::move(source_noise), {}
        ));
    }
    const auto profile_prepared = profile::Clock::now();
    auto output = model_->generator_engine().run(inputs, {"audio"});
    check_cancelled(cancelled);
    const size_t expected_samples = T * (model_->config().sample_rate / kRealtimeFeatureFrameRate);
    if (output.size() < expected_samples) {
        throw std::runtime_error("Offline Generator returned too few audio samples: "
            + std::to_string(output.size()) + " < " + std::to_string(expected_samples));
    }
    generator_windows_.fetch_add(1, std::memory_order_relaxed);
    if (profile::enabled()) {
        const auto profile_done = profile::Clock::now();
        spdlog::info(
            "[profile][generator] frames={} prepare={:.3f}ms engine={:.3f}ms total={:.3f}ms",
            T, profile::elapsed_ms(profile_start, profile_prepared),
            profile::elapsed_ms(profile_prepared, profile_done),
            profile::elapsed_ms(profile_start, profile_done));
    }
    return output;
}

std::vector<float> RVCInferencer::apply_rms_mix(
    const std::vector<float>& original_16k,
    std::vector<float> audio_out,
    const SessionParams& params
) {
    if (params.rms_mix_rate >= 1.0f || original_16k.empty() || audio_out.empty()) {
        return audio_out;
    }
    const auto rms_curve = [](const std::vector<float>& samples, uint32_t sample_rate) {
        const size_t frame_size = std::max<size_t>(1, sample_rate);
        const size_t hop_size = std::max<size_t>(1, sample_rate / 2);
        const size_t center_pad = frame_size / 2;
        std::vector<float> result;
        for (size_t center = 0; center <= samples.size(); center += hop_size) {
            const size_t start = center > center_pad ? center - center_pad : 0;
            const size_t end = std::min(samples.size(), center + center_pad);
            float sum = 0.0f;
            for (size_t i = start; i < end; ++i) sum += samples[i] * samples[i];
            result.push_back(std::sqrt(sum / static_cast<float>(frame_size)));
        }
        return result;
    };
    const auto input_rms = rms_curve(original_16k, 16000);
    const auto output_rms = rms_curve(audio_out, model_->config().sample_rate);
    const auto interpolate = [&](const std::vector<float>& curve, size_t sample) {
        if (curve.size() == 1) return curve.front();
        const float source = (static_cast<float>(sample) + 0.5f)
            * static_cast<float>(curve.size()) / static_cast<float>(audio_out.size()) - 0.5f;
        const float clamped = std::clamp(source, 0.0f, static_cast<float>(curve.size() - 1));
        const size_t left = static_cast<size_t>(clamped);
        const size_t right = std::min(left + 1, curve.size() - 1);
        const float amount = clamped - static_cast<float>(left);
        return curve[left] * (1.0f - amount) + curve[right] * amount;
    };
    for (size_t i = 0; i < audio_out.size(); ++i) {
        const float in_level = interpolate(input_rms, i);
        const float out_level = std::max(interpolate(output_rms, i), 1e-6f);
        const float correction = std::pow(std::max(in_level, 1e-6f) / out_level,
                                          1.0f - params.rms_mix_rate);
        audio_out[i] *= correction;
    }
    return audio_out;
}

} // namespace rvc
