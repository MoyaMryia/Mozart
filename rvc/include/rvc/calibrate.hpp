#pragma once

// calibrate.hpp — 5 s 闭环一键试音校准核心（SPEC-03 RVC_CALIBRATE = 0x030A）

#include <cstddef>
#include <cstdint>
#include <functional>
#include <string>
#include <vector>

#include <nlohmann/json.hpp>

#include "rvc/index_search.hpp"
#include "rvc/sculptor.hpp"

namespace rvc {

inline constexpr size_t kCalibrateTargetFrames = 250;
inline constexpr int kCalibrateCaptureTimeoutMs = 6000;

struct RvcCalibrateDiagnostics {
    double user_median_f0_hz = 0.0;
    double target_f0_hz = 0.0;
    uint32_t voiced_frames = 0;
    double voiced_duration_s = 0.0;
    double input_peak_dbfs = 0.0;
    double noise_floor_dbfs = 0.0;
    double snr_db = 0.0;
    bool has_index = false;
};

struct RvcCalibrateOutput {
    int32_t pitch_shift = 0;
    double index_rate = 0.0;
    double protect = 0.33;
    double rms_mix_rate = 0.0;
    RvcCalibrateDiagnostics diagnostics{};
};

enum class CalibrateStatus {
    Ok,
    InvalidArgument,
    NotLoaded,
    NotReady,
    Busy,
    InferenceFailed,
    Unsupported,
    Internal,
};

struct CalibrationEngineOps {
    std::function<std::vector<float>(const std::vector<float>& audio_hpf)> extract_f0_100hz;
    std::function<std::vector<float>(const std::vector<float>& audio_hpf)> extract_features_50hz;
    std::function<std::vector<float>(
        const std::vector<float>& feats_100hz,
        const std::vector<float>& pitchf_100hz,
        const std::vector<int64_t>& pitch_100hz)> synthesize;
};

// 执行 Gates 1–8 与四步闭环校准。
// audio_16k 为未归一化的原始 16 kHz 单声道 PCM。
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
);

bool calibrate_output_is_finite(const RvcCalibrateOutput& out);
nlohmann::json calibrate_output_to_json(const RvcCalibrateOutput& out);

} // namespace rvc
