// 搬运自 Mozart-Old/rvc-backend/include/rvc/feature_extractor.hpp，
// 删去了零调用方的诊断入口 extract_mel（compute_mel 内部版保留）。
#pragma once

#include <cstdint>
#include <vector>
#include <memory>
#include <mutex>
#include <shared_mutex>
#include <string>
#include <filesystem>
#include <optional>

#include "rvc/onnx_engine.hpp"

namespace rvc {

class FeatureExtractor {
public:
    FeatureExtractor(
        const std::filesystem::path& hubert_path,
        const std::optional<std::filesystem::path>& rmvpe_path,
        const std::string& device = "cuda",
        bool half = false,
        bool mock_hubert = true,
        bool mock_rmvpe = true,
        const std::optional<std::filesystem::path>& realtime_hubert_path = std::nullopt,
        const std::optional<std::filesystem::path>& realtime_rmvpe_path = std::nullopt,
        bool defer_quality = false,
        bool defer_realtime = true
    );

    virtual ~FeatureExtractor();

    virtual std::vector<float> extract_f0(
        const std::vector<float>& audio,
        uint32_t sample_rate = 16000,
        const std::string& method = "rmvpe"
    );

    virtual std::vector<float> extract_features(
        const std::vector<float>& audio,
        uint32_t sample_rate = 16000
    );

    virtual std::vector<float> extract_f0_realtime(
        const std::vector<float>& audio,
        uint32_t sample_rate = 16000,
        const std::string& method = "rmvpe"
    );

    virtual std::vector<float> extract_features_realtime(
        const std::vector<float>& audio,
        uint32_t sample_rate = 16000
    );

    void ensure_realtime_engines();
    void release_all_engines();

    bool is_hubert_loaded() const {
        std::shared_lock<std::shared_mutex> lock(quality_mutex_);
        return hubert_engine_ && hubert_engine_->loaded();
    }
    bool is_rmvpe_loaded() const {
        std::shared_lock<std::shared_mutex> lock(quality_mutex_);
        return rmvpe_engine_ && rmvpe_engine_->loaded();
    }
    bool is_realtime_hubert_loaded() const {
        std::shared_lock<std::shared_mutex> lock(realtime_mutex_);
        return realtime_hubert_engine_ && realtime_hubert_engine_->loaded();
    }
    bool is_realtime_rmvpe_loaded() const {
        std::shared_lock<std::shared_mutex> lock(realtime_mutex_);
        return realtime_rmvpe_engine_ && realtime_rmvpe_engine_->loaded();
    }
    std::map<std::string, std::string> runtime_info() const;
    bool supports_realtime_hubert_samples(size_t samples) const;
    bool supports_realtime_rmvpe_frames(size_t frames) const;

    static void fft_radix2(std::vector<float>& re, std::vector<float>& im);
    static std::vector<float> compute_mel(const std::vector<float>& audio,
                                          uint32_t sample_rate,
                                          int n_mels = 128, int n_fft = 1024,
                                          int hop_length = 160);

private:
    void record_active_runtime(const char* role, const IEngine& engine, const std::string& reason = "");
    std::vector<float> run_feature_engine(IEngine& engine, const char* role, const char* input,
        const std::vector<int64_t>& shape, const std::vector<float>& data,
        const char* output, const std::string& reason = "");
    void ensure_quality_engines();
    mutable std::shared_mutex quality_mutex_;
    mutable std::shared_mutex realtime_mutex_;
    mutable std::mutex onnx_fallback_mutex_;
    bool quality_initialized_ = false;
    bool realtime_initialized_ = false;
    mutable std::mutex runtime_mutex_;
    std::map<std::string, std::string> active_runtime_;
    std::filesystem::path hubert_path_;
    std::optional<std::filesystem::path> rmvpe_path_;
    std::optional<std::filesystem::path> realtime_hubert_path_;
    std::optional<std::filesystem::path> realtime_rmvpe_path_;
    std::string device_;
    bool half_;
    bool mock_hubert_;
    bool mock_rmvpe_;

    std::unique_ptr<IEngine> hubert_engine_;
    std::unique_ptr<IEngine> rmvpe_engine_;
    std::unique_ptr<IEngine> realtime_hubert_engine_;
    std::unique_ptr<IEngine> realtime_rmvpe_engine_;
    // 固定形状 TRT 引擎的动态 ONNX 兜底（file 模式全长输入）
    std::unique_ptr<IEngine> hubert_onnx_engine_;
    std::unique_ptr<IEngine> rmvpe_onnx_engine_;

    std::vector<float> extract_f0_impl(
        const std::vector<float>& audio,
        uint32_t sample_rate,
        const std::string& method,
        bool realtime
    );
    std::vector<float> extract_features_impl(
        const std::vector<float>& audio,
        uint32_t sample_rate,
        bool realtime
    );
};

} // namespace rvc
