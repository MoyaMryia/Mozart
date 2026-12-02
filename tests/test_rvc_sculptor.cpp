// RVC production inferencer with deterministic engines and a small IVF index.
#include "rvc/inferencer.hpp"
#include "rvc/realtime_geometry.hpp"

#include <algorithm>
#include <cmath>
#include <cstdlib>
#include <fstream>
#include <stdexcept>
#include <string_view>

using namespace rvc;

namespace {

constexpr size_t kDim = 4;
constexpr uint32_t kRate = 32000;
constexpr size_t kHop = kRealtimeFeatureHop;
constexpr size_t kOutHop = kRate / kRealtimeFeatureFrameRate;
constexpr size_t kPad = kRealtimeFeatureFrameRate;
constexpr size_t kWindow = 280;
constexpr size_t kStep = 8;
constexpr float kVoice = 211.25f;
constexpr float kIndexValue = 9.0f;
constexpr float kWave = 0.25f;

void require(bool ok, const char* reason) {
    if (!ok) throw std::runtime_error(reason);
}

bool near(float actual, float expected, float tolerance = 1e-4f) {
    return std::abs(actual - expected) < tolerance;
}

struct TempDir {
    std::filesystem::path path;
    TempDir() {
        auto pattern = (std::filesystem::temp_directory_path() / "mozart-rvc-sculptor-XXXXXX").string();
        if (const char* created = ::mkdtemp(pattern.data())) path = created;
        else throw std::runtime_error("cannot create temporary model directory");
    }
    ~TempDir() {
        std::error_code error;
        std::filesystem::remove_all(path, error);
    }
};

void write_index(const std::filesystem::path& path) {
    std::ofstream out(path, std::ios::binary);
    const auto binary = [&out](auto v) { out.write(reinterpret_cast<const char*>(&v), sizeof(v)); };
    constexpr int64_t kEntries = IndexSearch::kNeighbours;
    const auto header = [&](std::string_view tag, int64_t rows) {
        out << tag;
        binary(int32_t(kDim)); binary(rows); binary(int64_t{0x100000}); binary(int64_t{0x100000});
        binary(uint8_t{1}); binary(int32_t{1}); // trained, METRIC_L2
    };
    header("IwFl", kEntries);
    binary(int64_t{1}); binary(int64_t{1}); // nlist, nprobe
    header("IxF2", 1);
    binary(int64_t(kDim));
    for (size_t c = 0; c < kDim; ++c) binary(kIndexValue);
    binary(uint8_t{0}); binary(int64_t{0}); // NoMap
    out << "ilar";
    binary(int64_t{1}); binary(int64_t(kDim * sizeof(float)));
    out << "full";
    binary(int64_t{1}); binary(kEntries);
    for (size_t i = 0; i < kEntries * kDim; ++i) binary(kIndexValue);
    for (int64_t i = 0; i < kEntries; ++i) binary(i);
    require(bool(out), "cannot write test index");
}

const OnnxInput& tensor(const std::vector<OnnxInput>& inputs, std::string_view name) {
    for (const auto& input : inputs) if (input.name == name) return input;
    throw std::runtime_error("missing input " + std::string(name));
}

float shaped_f0(size_t t) { return t % 8 >= 2 ? kVoice : 0.0f; }
float raw_gain(size_t t) { return t % 79 < 27 ? 9.0f : -2.0f; }
float varying_f0(size_t t) { return 90.0f + float((t * 11) % 73); }
float raw_feat(size_t frame50hz) { return 0.125f + 0.001f * frame50hz; }

struct Records {
    std::vector<std::vector<float>> sculptor_features;
    std::vector<std::vector<float>> intent;
    std::vector<std::vector<OnnxInput>> generator;
    std::vector<OnnxInput> front;
    std::vector<OnnxInput> decoder;
    std::atomic<bool>* cancel = nullptr;
    float wave = kWave;
    bool malformed_sculptor = false;
    bool truncate_generator = false;
};

class Engine final : public IEngine {
public:
    Engine(std::string role, int64_t frames, int64_t maximum, Records& record)
        : role_(std::move(role)), frames_(frames), maximum_(maximum), record_(record) {}
    bool load(const std::filesystem::path&) override { return true; }
    bool loaded() const override { return true; }
    void unload() override {}
    std::optional<OnnxInput::Type> input_type(const std::string&) const override {
        return OnnxInput::Type::Float;
    }
    std::vector<int64_t> input_shape(const std::string& name) const override {
        const auto g = derive_realtime_geometry(kRate);
        const int64_t steps = role_ == "test-front" ? g.front_frames : g.return_frames;
        if (name == "hubert_upsampled") return {1, kWindow, kDim};
        if (name == "intent_signals") return {1, kWindow, 4};
        if (name == "cond") return {1, 4};
        if (name == "feats") return {1, role_ == "test" ? frames_ : steps, kDim};
        if (name == "latent_noise" || name == "z") return {1, 1, steps};
        if (name == "pitch" || name == "pitchf") return {1, steps};
        if (name == "source_noise") return {1, int64_t(kOutHop) * steps, 1};
        if (name == "source_phase") return {1, 1, 1};
        return {1};
    }
    std::vector<int64_t> max_input_shape(const std::string& name) const override {
        if (role_ == "test" && name == "feats") return {1, maximum_, kDim};
        return input_shape(name);
    }
    std::vector<float> run(const std::vector<const char*>&,
                           const std::vector<std::vector<int64_t>>&,
                           const std::vector<std::vector<float>>&,
                           const std::vector<const char*>&) override {
        throw std::runtime_error("unexpected untyped engine call");
    }
    std::vector<float> run(const std::vector<OnnxInput>& inputs,
                           const std::vector<const char*>&) override {
        if (role_ == "sculptor") {
            const auto& features = tensor(inputs, "hubert_upsampled");
            const auto& intent = tensor(inputs, "intent_signals");
            require(features.shape == input_shape("hubert_upsampled") && features.floats.size() == kWindow * kDim,
                    "Sculptor feature shape must be fixed");
            require(intent.shape == input_shape("intent_signals") && intent.floats.size() == kWindow * 4,
                    "Sculptor intent shape must be fixed");
            record_.sculptor_features.push_back(features.floats);
            record_.intent.push_back(intent.floats);
            if (record_.cancel && record_.intent.size() == 2) record_.cancel->store(true);
            std::vector<float> out(kWindow * (3 + kDim));
            for (size_t t = 0; t < kWindow; ++t) {
                auto* row = out.data() + t * (3 + kDim);
                row[0] = std::log(kVoice);
                row[1] = shaped_f0(t) > 0.0f ? 1.0f : -1.0f;
                row[2] = raw_gain(t + (record_.intent.size() - 1) * kStep);
                for (size_t c = 0; c < kDim; ++c) row[c + 3] = features.floats[t * kDim + c] + 1.0f;
            }
            if (record_.malformed_sculptor) out.pop_back();
            return out;
        }
        if (role_ == "test-front") {
            record_.front = inputs;
            return std::vector<float>(derive_realtime_geometry(kRate).return_frames);
        }
        const size_t frames = tensor(inputs, "pitchf").shape[1];
        if (role_ == "test-decoder") record_.decoder = inputs;
        else {
            require(frames_ < 0 || int64_t(frames) == frames_, "static generator frame count");
            require(maximum_ < 0 || int64_t(frames) <= maximum_, "generator profile exceeded");
            record_.generator.push_back(inputs);
        }
        return std::vector<float>(frames * kOutHop - (role_ == "test" && record_.truncate_generator), record_.wave);
    }

private:
    std::string role_;
    int64_t frames_;
    int64_t maximum_;
    Records& record_;
};

class Features final : public FeatureExtractor {
public:
    Features() : FeatureExtractor({}, std::nullopt, "cpu", false, true, true,
                                 std::nullopt, std::nullopt, true) {}
    bool voiced = true;
    bool vary_file_f0 = false;
    std::optional<size_t> realtime_f0_origin;
    std::vector<float> extract_features(const std::vector<float>& audio, uint32_t) override {
        const size_t n = (audio.size() - kRealtimeHubertReceptive) / kRealtimeHubertHop + 1;
        std::vector<float> result(n * kDim);
        for (size_t i = 0; i < n; ++i) std::fill_n(result.data() + i * kDim, kDim, raw_feat(i));
        return result;
    }
    std::vector<float> extract_features_realtime(const std::vector<float>& audio, uint32_t sr) override {
        return extract_features(audio, sr);
    }
    std::vector<float> extract_f0(const std::vector<float>& audio, uint32_t, const std::string&) override {
        std::vector<float> result(audio.size() / kHop + 1, voiced ? 120.0f : 0.0f);
        if (voiced) std::fill_n(result.begin(), kPad, 70.0f); // reflected head has different F0
        if (vary_file_f0) {
            for (size_t t = kPad; t < result.size(); ++t) result[t] = varying_f0(t - kPad);
        }
        return result;
    }
    std::vector<float> extract_f0_realtime(const std::vector<float>& audio, uint32_t, const std::string&) override {
        std::vector<float> result(audio.size() / kHop + 1);
        for (size_t i = 0; i < result.size(); ++i) {
            result[i] = realtime_f0_origin ? varying_f0(*realtime_f0_origin + i) : i % 2 ? 120.0f : 0.0f;
        }
        return result;
    }
};

struct Fixture {
    TempDir dir;
    Records rec;
    std::shared_ptr<RVCModel> model;
    std::shared_ptr<Features> extractor = std::make_shared<Features>();
    Fixture(int64_t frames, int64_t maximum, bool sculptor = true, bool bad_output = false) {
        std::ofstream(dir.path / "config.json") << R"({"data":{"sampling_rate":32000},"model":{"emb_channels":4}})";
        for (auto label : {"test.onnx", "test-front.onnx", "test-decoder.onnx"}) (void)std::ofstream(dir.path / label);
        if (sculptor) {
            (void)std::ofstream(dir.path / "sculptor.onnx");
            std::ofstream(dir.path / "sculptor.json") << R"({"gender":1,"target_f0":200,"target_f0_std":2,"softness":0.6})";
        }
        write_index(dir.path / "test.index");
        model = std::make_shared<RVCModel>("test", dir.path, [this, frames, maximum](const auto& path) {
            return std::make_unique<Engine>(path.stem().string(), frames, maximum, rec);
        });
        rec.malformed_sculptor = bad_output;
        const bool loaded = model->load("cpu");
        if (bad_output) {
            require(!loaded && !model->has_sculptor(), "bad Sculptor output must fail during warmup");
            return;
        }
        require(loaded && model->has_sculptor() == sculptor && model->index().loaded(), "mock model load");
        rec = {}; // discard warmup calls
        model->index().set_nprobe(3);
    }
    RVCInferencer inferencer(uint32_t output_rate = kRate) {
        return RVCInferencer(model, extractor, 16000, output_rate, "rmvpe", 12, 1.0f, 0.0f, 0.25f);
    }
};

std::vector<float> signal(size_t samples) {
    std::vector<float> out(samples);
    for (size_t i = 0; i < samples; ++i) out[i] = 0.02f * std::cos(0.09f * i) * (1 + (i / kHop) % 6);
    return out;
}

double smooth_db(size_t frame, size_t frames) {
    // Independent sample-level oracle for the file gain envelope.
    double sum = 0.0, norm = 0.0;
    for (int k = -18; k <= 18; ++k) {
        const auto index = std::clamp(int64_t(frame) + k, int64_t{0}, int64_t(frames - 1));
        const double weight = std::exp(-k * k / 72.0);
        sum += weight * std::clamp(raw_gain(index), -4.0f, 4.0f);
        norm += weight;
    }
    return sum / norm;
}

bool gain_at(const std::vector<float>& output, size_t sample, size_t frames, double fade = 1.0) {
    const size_t lo = sample / kOutHop;
    const double frac = double(sample % kOutHop) / kOutHop;
    const double db = (1.0 - frac) * smooth_db(lo, frames)
        + frac * smooth_db(std::min(lo + 1, frames - 1), frames);
    return near(output.at(sample), kWave * fade * std::pow(10.0, db / 20.0), 1e-5f);
}

void file_shape(int64_t static_frames, int64_t maximum, size_t real_frames, size_t leading,
                bool split, bool partial_tail = false) {
    Fixture f(static_frames, maximum);
    f.extractor->vary_file_f0 = true;
    auto infer = f.inferencer();
    const auto audio = signal(real_frames * kHop - (partial_tail ? 17 : 0));
    const auto output = infer.infer(audio);
    require(output.size() == audio.size() * kRate / 16000, "file output preserves the exact sample length");
    require(output.back() > 0.15f, "the final real sample must not be replaced by zeros");
    require(f.model->index().nprobe() == 3, "automatic file path must not touch the index");
    const auto& windows = f.rec.sculptor_features;
    const auto& intents = f.rec.intent;
    const size_t expected = real_frames <= kWindow ? 1 : 1 + (real_frames - kWindow + kStep - 1) / kStep;
    require(windows.size() == expected, "one Sculptor call per causal window");
    require(intents[0][0] == 0.0f && intents[0][1] == 0.0f && intents[0][2] == 0.0f,
            "first real frame starts a fresh energy and F0 baseline");
    IntentSignalState oracle;
    for (size_t t = 0; t < real_frames; ++t) {
        // Channel 1 depends only on F0, not on the normalizer or high-pass filter.
        const auto want = oracle.compute_frame(audio.data(), audio.size(), t * kHop, varying_f0(t));
        const size_t win = t < kWindow ? 0 : 1 + (t - kWindow) / kStep;
        require(intents[win][(t - win * kStep) * 4 + 1] == want[1],
                "a varying F0 trace aligns with every real intent frame");
    }
    for (size_t i = 1; i < windows.size(); ++i) {
        require(std::equal(windows[i - 1].begin() + kStep * kDim, windows[i - 1].end(), windows[i].begin()),
                "Sculptor reuses unmodified HuBERT history on the block grid");
        require(std::equal(intents[i - 1].begin() + kStep * 4, intents[i - 1].end(), intents[i].begin()),
                "Sculptor intent stays aligned with overlapping features");
    }
    const size_t tail = real_frames - (windows.size() - 1) * kStep - 1;
    require(windows.back()[tail * kDim] == windows.back().back()
            && intents.back()[tail * 4 + 3] == intents.back().back(), "short tail is extended, not emitted");
    require(infer.generator_window_count() == f.rec.generator.size(), "progress counts only Generator windows");
    require(split ? f.rec.generator.size() > 1 : f.rec.generator.size() == 1, "selected Generator path");
    if (!split) {
        require(near(windows[0][0], raw_feat(leading / 2)), "HuBERT starts at the real frame, not the left pad");
        require(gain_at(output, 0, real_frames), "file uses clamped and smoothed gain instead of RMS mix");
        if (real_frames > kWindow) require(gain_at(output, kWindow * kOutHop, real_frames), "gain is smoothed across the Sculptor hop");
    }
    const auto frames = static_frames > 0 ? static_frames : maximum;
    // Golden file-window geometry in 100 Hz frames: T=200/398/820.
    const size_t pad = frames == 200 ? 50 : 100;
    const size_t hop = frames == 200 ? 80 : frames == 398 ? 178 : 600;
    if (split) {
        constexpr size_t overlap = 20 * kOutHop;
        for (size_t win = 1; win < f.rec.generator.size(); ++win) {
            const int64_t seam = (int64_t(win * hop) - int64_t(kPad)) * int64_t(kOutHop);
            for (const int64_t offset : {int64_t{-1}, int64_t{0}, int64_t{101}, int64_t(overlap - 1), int64_t(overlap)}) {
                const auto s = seam + offset;
                if (s < 0 || s >= int64_t(output.size())) continue;
                const double angle = std::acos(-1.0) * (offset + 0.5) / (2.0 * overlap);
                const double fade = offset >= 0 && offset < int64_t(overlap) ? std::sin(angle) + std::cos(angle) : 1.0;
                require(gain_at(output, s, real_frames, fade), "sample-level gain follows real time across Generator seams");
            }
        }
    }
    for (size_t i = 0; i < f.rec.generator.size(); ++i) {
        const auto& inputs = f.rec.generator[i];
        const auto& pitch = tensor(inputs, "pitchf").floats;
        const auto& feats = tensor(inputs, "feats").floats;
        const int64_t start = split ? int64_t(i * hop) - int64_t(pad + kPad) : -int64_t(leading);
        for (size_t t = 0; t < pitch.size(); ++t) {
            const size_t index = std::clamp(start + int64_t(t), int64_t{0}, int64_t(real_frames - 1));
            require(near(pitch[t], shaped_f0(index)), "Generator sees aligned Sculptor pitch with no unvoiced interpolation");
            if (split) {
                const size_t at = kPad + index;
                require(near(feats[t * kDim], raw_feat((at % hop + pad) / 2) + 1.0f),
                        "split HuBERT frame origin aligns with generator and pad extension");
            } else {
                const size_t win = index < kWindow ? 0 : 1 + (index - kWindow) / kStep;
                require(near(feats[t * kDim], windows[win][(index - win * kStep) * kDim] + 1.0f),
                        "Generator sees the fused features and corresponding pad extension");
            }
        }
        if (split && start > -int64_t(kPad)) {
            double cycles = 0.0;
            for (int64_t at = -int64_t(kPad); at < start; ++at) {
                cycles += shaped_f0(std::max(int64_t{0}, at)) / 100.0;
            }
            const float phase = tensor(inputs, "source_phase").floats[0];
            require(near(phase, std::fmod(cycles, 1.0), 0.002f), "window phase uses Sculptor F0 on the full axis");
        }
    }
}

auto excitation(const Records& rec) {
    return std::pair{tensor(rec.front, "latent_noise").floats, tensor(rec.decoder, "source_noise").floats};
}

void switching(bool sculptor) {
    Fixture f(-1, -1, sculptor);
    auto infer = f.inferencer();
    const auto g = derive_realtime_geometry(kRate);
    const RvcRealtimeRequest request{g.window_samples, g.skip_head, g.return_frames, g.decoder_out_samples};
    const auto block = signal(g.hubert_samples);
    const auto file = signal(100 * kHop);
    const auto read_pitch = [&] { return tensor(f.rec.decoder, "pitchf").floats; };
    const auto auto_audio = infer.infer_realtime(block, request);
    const auto auto_pitch = read_pitch();
    const auto first_excitation = excitation(f.rec);
    const auto first_pitch = tensor(f.rec.front, "pitch").floats;
    const float auto_f0 = sculptor ? kVoice : 120.0f;
    require(near(*std::max_element(auto_pitch.begin(), auto_pitch.end()), auto_f0), "automatic realtime pitch");
    require(f.model->index().nprobe() == 3, "automatic realtime path does not touch the index");
    if (!sculptor) {
        require(auto_audio[0] == kWave, "neutral realtime does not apply RMS mix");
        const auto neutral_file = infer.infer(file);
        const auto& gen = f.rec.generator.back();
        require(near(tensor(gen, "pitchf").floats[kPad], 120.0f), "neutral file ignores manual pitch");
        require(near(tensor(gen, "feats").floats[kPad * kDim], raw_feat(kPad / 2)), "neutral file skips retrieval");
        require(neutral_file[0] == kWave, "neutral file does not apply RMS mix");
    }
    const auto shape_calls = f.rec.intent.size();
    infer.set_parameters("rmvpe", 12, 1.0f, 0.0f, 0.25f, 1, true);
    const auto manual_audio = infer.infer_realtime(block, request);
    const auto manual_pitch = read_pitch();
    require(near(*std::max_element(manual_pitch.begin(), manual_pitch.end()), 240.0f), "manual realtime pitch shift");
    const auto& feats = tensor(f.rec.front, "feats").floats;
    for (size_t t = 0; t < manual_pitch.size(); ++t) {
        const size_t frame = g.skip_head + t;
        const float raw = raw_feat(std::min(frame / 2, g.hubert_frames - 1));
        require(near(feats[frame * kDim], manual_pitch[t] > 0.0f ? kIndexValue : 0.25f * kIndexValue + 0.75f * raw),
                "manual realtime retrieval and protect");
    }
    require(manual_audio[0] < 0.15f, "manual realtime RMS mix follows quiet input");
    infer.set_parameters("rmvpe", 12, 1.0f, 1.0f, 0.5f, 1, true);
    infer.infer_realtime(block, request);
    const auto& bypass = tensor(f.rec.front, "feats").floats;
    for (size_t t = g.skip_head; t < g.front_frames; ++t) {
        require(near(bypass[t * kDim], kIndexValue), "manual realtime protect=0.5 bypasses protection");
    }
    infer.set_parameters("rmvpe", 12, 1.0f, 0.0f, 0.25f, 1, true);
    const auto manual_file = infer.infer(file);
    const auto& gen = f.rec.generator.back();
    require(near(tensor(gen, "pitchf").floats[kPad], 240.0f), "manual file pitch shift");
    require(near(tensor(gen, "feats").floats[kPad * kDim], kIndexValue), "manual file retrieval");
    require(manual_file[0] < 0.15f, "manual file RMS mix follows quiet input");
    f.extractor->voiced = false;
    infer.set_parameters("rmvpe", 12, 0.5f, 1.0f, 0.25f, 1, true);
    const auto protected_file = infer.infer(file);
    const float raw = raw_feat(kPad / 2);
    const auto& next = f.rec.generator.back();
    require(near(tensor(next, "feats").floats[kPad * kDim], 0.25f * (kIndexValue + raw) / 2 + 0.75f * raw),
            "manual file index_rate and protect blend on unvoiced input");
    require(protected_file[0] == kWave, "manual file RMS at 1.0 is identity");
    require(f.rec.intent.size() == shape_calls, "manual mode bypasses the Sculptor engine in both chains");
    infer.set_parameters("rmvpe", -12, 1.0f, 0.0f, 0.25f);
    infer.infer_realtime(block, request);
    const auto after = read_pitch();
    require(near(*std::max_element(after.begin(), after.end()), auto_f0), "switching back leaves no shifted pitch in history");
    require(f.rec.intent.size() == shape_calls + (sculptor ? 1 : 0), "automatic engine resumes without restart");
    const auto switched_noise = excitation(f.rec);
    const auto switched_pitch = tensor(f.rec.front, "pitch").floats;
    const auto switched_intent = sculptor ? f.rec.intent.back() : std::vector<float>{};
    auto control = f.inferencer();
    for (int n = 0; n < 4; ++n) control.infer_realtime(block, request);
    require(switched_noise != first_excitation && excitation(f.rec) == switched_noise,
            "hot updates preserve the excitation stream");
    require(tensor(f.rec.front, "pitch").floats == switched_pitch,
            "hot updates preserve the unshifted pitch history");
    if (sculptor) require(f.rec.intent.back() == switched_intent, "manual blocks preserve the automatic intent timeline");
    infer.reset_realtime();
    infer.infer_realtime(block, request);
    require(excitation(f.rec) == first_excitation && tensor(f.rec.front, "pitch").floats == first_pitch,
            "reset restores the original excitation seed and pitch history");
}

void realtime_intent_matches_single_pass() {
    Fixture f(-1, -1);
    auto infer = f.inferencer();
    const auto g = derive_realtime_geometry(kRate);
    const RvcRealtimeRequest request{g.window_samples, g.skip_head, g.return_frames, g.decoder_out_samples};
    constexpr size_t advance = 24;
    constexpr size_t blocks = 5;
    const auto input = signal((kWindow + (blocks - 1) * advance) * kHop);
    IntentSignalState oracle;
    std::vector<float> golden((kWindow - advance) * 4, 0.0f);
    for (size_t b = 0; b < blocks; ++b) {
        if (b == 2) {
            infer.advance_realtime_silence(advance);
            // A skipped block shifts the cache but does not feed the EMA.
            golden.insert(golden.end(), advance * 4, 0.0f);
            continue;
        }
        const size_t begin = b * advance;
        const size_t end = begin + kWindow;
        // Mock RMVPE returns 32 frames, the last of which corresponds to the right edge.
        f.extractor->realtime_f0_origin = end - 31;
        infer.infer_realtime({input.begin() + begin * kHop, input.begin() + end * kHop}, request);
        for (size_t t = end - advance; t < end; ++t) {
            const auto frame = oracle.compute_frame(input.data(), input.size(), t * kHop, varying_f0(t));
            golden.insert(golden.end(), frame.begin(), frame.end());
        }
        const auto& actual = f.rec.intent.back();
        require(std::equal(actual.begin(), actual.end(), golden.end() - actual.size()),
                "rolling Sculptor intent equals the chronological single-pass EMA at every frame");
    }
}

void silence_advances_realtime_pitch() {
    Fixture f(-1, -1, false);
    auto infer = f.inferencer();
    const auto g = derive_realtime_geometry(kRate);
    const RvcRealtimeRequest request{g.window_samples, g.skip_head, g.return_frames, g.decoder_out_samples};
    const auto block = signal(g.hubert_samples);
    infer.infer_realtime(block, request);
    const auto first = tensor(f.rec.front, "pitch").floats;
    require(first[first.size() - 2] > 1.0f, "voiced pitch was cached before skipping silence");
    infer.advance_realtime_silence(24);
    infer.infer_realtime(block, request);
    const auto& after = tensor(f.rec.front, "pitch").floats;
    require(std::equal(after.begin(), after.end() - 48, first.begin() + 48),
            "silence advances the unshifted pitch history by exactly one block");
    require(std::all_of(after.end() - 48, after.end() - 28, [](float v) { return v == 0.0f; }),
            "skipped frames are silent outside the RMVPE overlap that gets recomputed");
}

void file_extreme_lengths_and_engine_failure() {
    for (const int64_t frames : {-1, 200}) {
        Fixture f(frames, frames);
        for (const size_t samples : {1, 159, 160, 161}) {
            f.rec = {};
            auto infer = f.inferencer();
            const auto input = signal(samples);
            const auto output = infer.infer(input);
            const auto real_frames = (samples + kHop - 1) / kHop;
            require(output.size() == 2 * samples && gain_at(output, output.size() - 1, real_frames),
                    "extreme short file has the exact real sample count and aligned tail gain");
            require(f.rec.intent.size() == 1 && f.rec.generator.size() == 1,
                    "extreme short file produces one window in each engine");
        }
        f.rec.truncate_generator = true;
        auto infer = f.inferencer();
        try {
            infer.infer(signal(frames == 200 ? 300 * kHop : 161));
            throw std::logic_error("truncated generator audio was accepted");
        } catch (const std::runtime_error& error) {
            require(std::string_view(error.what()).starts_with("Offline Generator returned too few audio samples"),
                    "truncated generator audio is rejected at the engine boundary");
            require(infer.generator_window_count() == 0, "failed generator windows do not count as complete");
        }
    }
}

void cancelled_and_isolated() {
    Fixture f(-1, -1);
    auto infer = f.inferencer();
    auto control = f.inferencer();
    const auto g = derive_realtime_geometry(kRate);
    const RvcRealtimeRequest request{g.window_samples, g.skip_head, g.return_frames, g.decoder_out_samples};
    const auto block = signal(g.hubert_samples);
    infer.infer_realtime(block, request);
    control.infer_realtime(block, request);
    f.rec.intent.clear();
    std::atomic<bool> cancel{false};
    f.rec.cancel = &cancel;
    try {
        infer.infer(signal(620 * kHop), &cancel);
        throw std::runtime_error("expected file cancellation");
    } catch (const InferenceCancelled&) {}
    f.rec.cancel = nullptr;
    require(f.rec.intent.size() == 2 && f.rec.generator.empty(), "cancel stops at the next Sculptor window");
    f.rec.wave = 1.0f;
    const auto output = infer.infer(signal(73 * kHop));
    require(near(*std::max_element(output.begin(), output.end()), 0.99f), "file applies final peak limiting");
    // Bypass shaping for the next block to observe the unshifted pitch history.
    infer.set_parameters("rmvpe", 0, 0, 1, 0.33f, 1, true);
    control.set_parameters("rmvpe", 0, 0, 1, 0.33f, 1, true);
    infer.infer_realtime(block, request);
    const auto noise = excitation(f.rec);
    const auto pitch = tensor(f.rec.front, "pitch").floats;
    control.infer_realtime(block, request);
    require(excitation(f.rec) == noise && tensor(f.rec.front, "pitch").floats == pitch,
            "file jobs do not touch realtime pitch history or excitation");
    infer.set_parameters("rmvpe", 0, 0, 1, 0.33f);
    control.set_parameters("rmvpe", 0, 0, 1, 0.33f);
    infer.infer_realtime(block, request);
    const auto after = f.rec.intent.back();
    control.infer_realtime(block, request);
    require(f.rec.intent.back() == after, "file jobs do not change real-time intent history or EMA");
    auto resampled = f.inferencer(48000);
    const auto input = signal(73 * kHop - 17);
    const auto up = resampled.infer(input);
    require(up.size() == input.size() * 3, "Sculptor output resampling preserves the real sample duration");
    require(near(*std::max_element(up.begin(), up.end()), 0.99f), "peak cap applies after resampling");
}

} // namespace

int main() {
    file_shape(-1, -1, 73, kPad, false, true);     // dynamic, short final window
    file_shape(-1, -1, 619, kPad, false);         // dynamic full, several Sculptor windows
    file_shape(820, 820, 622, kPad, false);       // static full with two real frames in the right-pad slack
    file_shape(200, 200, 73, 50, false);          // static single window
    file_shape(200, 200, 619, 0, true);           // static split
    file_shape(-1, 398, 619, 0, true);            // dynamic profile fallback to split
    file_shape(-1, 820, 623, 0, true, true);     // just outside a dynamic profile
    const Fixture invalid_output(-1, -1, true, true);
    switching(false);
    switching(true);
    realtime_intent_matches_single_pass();
    silence_advances_realtime_pitch();
    file_extreme_lengths_and_engine_failure();
    cancelled_and_isolated();
}
