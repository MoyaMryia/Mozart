// 搬运自 Mozart-Old/rvc-backend/include/rvc/model_loader.hpp；
// 多模型适配：加载前为新模型腾出缓存槽位。
#pragma once

#include <cstdint>
#include <string>
#include <vector>
#include <memory>
#include <map>
#include <filesystem>
#include <mutex>
#include <optional>
#include <atomic>
#include <functional>

#include "config/rvc_config.h"
#include "rvc/onnx_engine.hpp"
#include "rvc/index_search.hpp"
#include "rvc/sculptor.hpp"

namespace rvc {

struct RVCModelConfig {
    uint32_t sample_rate = 48000;
    uint32_t emb_channels = 768;
    uint32_t spk_id = 0;
    bool has_f0 = true;
    // config.json 的可选 "version" 字段；缺省派生为 sr{采样率}.emb{emb_channels}
    // （模型版本报告口径见 stream_session，SPEC-03）。
    std::string version;

    static std::optional<RVCModelConfig> from_json(const std::filesystem::path& path);
};

class RVCModel {
public:
    using EngineFactory = std::function<std::unique_ptr<IEngine>(const std::filesystem::path&)>;
    RVCModel(const std::string& model_id, const std::filesystem::path& model_dir,
             EngineFactory create_engine = make_engine);

    const std::string& id() const { return model_id_; }
    const std::filesystem::path& model_dir() const { return model_dir_; }
    const RVCModelConfig& config() const { return config_; }
    bool exists() const;
    bool loaded() const { return loaded_; }

    bool load(const std::string& device = "cuda", bool half = false);

    IEngine& generator_engine() { return *generator_engine_; }
    IEngine& realtime_front_engine() { return *realtime_front_engine_; }
    IEngine& realtime_decoder_engine() { return *realtime_decoder_engine_; }
    // 可选 L2 意图塑形器；has_sculptor() 为 false 时不得解引用。
    IEngine& realtime_sculptor_engine() { return *realtime_sculptor_engine_; }
    const SculptorParams& sculptor_params() const { return sculptor_params_; }
    const std::filesystem::path& sculptor_params_path() const { return sculptor_params_path_; }
    bool has_sculptor() const {
        return realtime_sculptor_engine_ && realtime_sculptor_engine_->loaded();
    }
    bool has_generator() const {
        return generator_engine_ && generator_engine_->loaded();
    }
    bool has_realtime_generator() const {
        return realtime_front_engine_ && realtime_front_engine_->loaded()
            && realtime_decoder_engine_ && realtime_decoder_engine_->loaded();
    }
    IndexSearch& index() { return index_; }

private:
    std::string model_id_;
    std::filesystem::path model_dir_;
    std::filesystem::path pth_path_;
    std::filesystem::path onnx_path_;
    std::filesystem::path realtime_front_path_;
    std::filesystem::path realtime_decoder_path_;
    std::filesystem::path realtime_sculptor_path_;
    std::filesystem::path sculptor_params_path_;
    std::filesystem::path index_path_;
    std::filesystem::path config_path_;
    EngineFactory create_engine_;
    RVCModelConfig config_;
    SculptorParams sculptor_params_;
    std::atomic<bool> loaded_{false};

    std::unique_ptr<IEngine> generator_engine_;
    std::unique_ptr<IEngine> realtime_front_engine_;
    std::unique_ptr<IEngine> realtime_decoder_engine_;
    std::unique_ptr<IEngine> realtime_sculptor_engine_;
    IndexSearch index_;

    bool load_generator(const std::string& device, bool half);
    bool load_realtime_generator();
    bool load_sculptor();
    bool load_index();
};

class ModelManager {
public:
    ModelManager(
        const std::filesystem::path& models_dir,
        const std::string& device = "cuda",
        bool half = false,
        size_t cache_limit = 2,
        std::vector<ModelEntry> registry = {},
        RVCModel::EngineFactory create_engine = make_engine
    );

    std::vector<std::map<std::string, std::string>> list_models() const;
    size_t reload_registry(std::vector<ModelEntry> registry);
    std::shared_ptr<RVCModel> get_model(const std::string& model_id);
    bool load_model(const std::string& model_id);
    std::shared_ptr<RVCModel> current_model() const;
    void unload_all();
    void trim_cache();
    size_t cached_model_count() const;
    size_t cache_limit() const { return cache_limit_; }

private:
    std::shared_ptr<RVCModel> get_model_locked(
        const std::string& model_id,
        std::vector<std::shared_ptr<RVCModel>>& evicted);
    void trim_cache_locked(
        size_t limit,
        std::vector<std::shared_ptr<RVCModel>>& evicted);

    std::filesystem::path models_dir_;
    std::vector<ModelEntry> registry_;
    std::string device_;
    bool half_;
    RVCModel::EngineFactory create_engine_;
    mutable std::mutex mutex_;
    std::mutex load_mutex_;
    std::string current_model_id_;
    std::map<std::string, std::shared_ptr<RVCModel>> models_;
    std::map<std::string, uint64_t> last_used_;
    uint64_t access_sequence_ = 0;
    const size_t cache_limit_;
};

} // namespace rvc
