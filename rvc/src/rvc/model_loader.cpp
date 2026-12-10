// 搬运自 Mozart-Old/rvc-backend/src/rvc/model_loader.cpp，改动：
//   - 未用形参标注 [[maybe_unused]]（-Werror）；
//   - RVCModelConfig 增加 model_version 报告口径（config.json 的 version
//     字段，缺省派生 sr{采样率}.emb{emb_channels}）。
#include "rvc/model_loader.hpp"
#include "rvc/realtime_geometry.hpp"
#include <spdlog/spdlog.h>
#include <fstream>
#include <nlohmann/json.hpp>
#include <algorithm>

namespace rvc {

namespace {

bool warmup_fixed_engine(
    IEngine& engine,
    const std::vector<const char*>& names,
    const char* output,
    std::optional<size_t> expected_elements = std::nullopt
) {
    std::vector<OnnxInput> inputs;
    inputs.reserve(names.size());
    int64_t sequence_frames = 0;
    const auto feats_shape = engine.input_shape("feats");
    if (feats_shape.size() >= 2) sequence_frames = feats_shape[1];
    for (const char* name : names) {
        auto shape = engine.input_shape(name);
        size_t elements = 1;
        for (const int64_t dimension : shape) {
            if (dimension <= 0) return false;
            elements *= static_cast<size_t>(dimension);
        }
        const auto type = engine.input_type(name).value_or(OnnxInput::Type::Float);
        std::vector<float> floats;
        std::vector<int64_t> integers;
        if (type == OnnxInput::Type::Int64) {
            integers.assign(elements, 0);
            if (std::string(name) == "p_len") {
                std::fill(integers.begin(), integers.end(), sequence_frames);
            } else if (std::string(name) == "pitch") {
                std::fill(integers.begin(), integers.end(), 1);
            }
        } else {
            floats.assign(elements, 0.0f);
            if (std::string(name) == "p_len") {
                std::fill(floats.begin(), floats.end(), static_cast<float>(sequence_frames));
            } else if (std::string(name) == "pitch") {
                std::fill(floats.begin(), floats.end(), 1.0f);
            }
        }
        inputs.push_back({
            name, std::move(shape), type, std::move(floats), std::move(integers)
        });
    }
    try {
        const auto values = engine.run(inputs, {output});
        if (expected_elements && values.size() != *expected_elements) {
            spdlog::error("{} warmup returned {} elements, expected {}", output,
                          values.size(), *expected_elements);
            return false;
        }
        return true;
    } catch (const std::exception& error) {
        spdlog::error("Realtime engine warmup failed: {}", error.what());
        return false;
    }
}

} // namespace

std::optional<RVCModelConfig> RVCModelConfig::from_json(const std::filesystem::path& path) {
    std::ifstream f(path);
    if (!f) {
        spdlog::error("Cannot open config: {}", path.string());
        return std::nullopt;
    }

    try {
        nlohmann::json j;
        f >> j;

        RVCModelConfig cfg;
        if (j.contains("data") && j["data"].contains("sampling_rate")) {
            cfg.sample_rate = j["data"]["sampling_rate"].get<uint32_t>();
        }
        if (j.contains("model") && j["model"].contains("emb_channels")) {
            cfg.emb_channels = j["model"]["emb_channels"].get<uint32_t>();
        }
        if (j.contains("spk") && j["spk"].contains("id")) {
            cfg.spk_id = j["spk"]["id"].get<uint32_t>();
        }
        if (j.contains("f0")) {
            cfg.has_f0 = j["f0"].get<bool>();
        }
        // 版本口径：config.json 带 "version" 用之；缺省派生内容签名。
        if (j.contains("version") && j["version"].is_string()) {
            cfg.version = j["version"].get<std::string>();
        } else {
            cfg.version = "sr" + std::to_string(cfg.sample_rate)
                + ".emb" + std::to_string(cfg.emb_channels);
        }
        return cfg;
    } catch (const std::exception& e) {
        spdlog::error("Failed to parse config {}: {}", path.string(), e.what());
        return std::nullopt;
    }
}

RVCModel::RVCModel(const std::string& model_id, const std::filesystem::path& model_dir,
                   EngineFactory create_engine)
    : model_id_(model_id)
    , model_dir_(model_dir)
    , pth_path_(model_dir / (model_id + ".pth"))
    , onnx_path_(model_dir / (model_id + ".onnx"))
    , realtime_front_path_(model_dir / (model_id + "-front.onnx"))
    , realtime_decoder_path_(model_dir / (model_id + "-decoder.onnx"))
    , realtime_sculptor_path_(model_dir / "sculptor.onnx")
    , sculptor_params_path_(model_dir / "sculptor.json")
    , index_path_(model_dir / (model_id + ".index"))
    , config_path_(model_dir / "config.json")
    , create_engine_(std::move(create_engine))
{}

bool RVCModel::exists() const {
    const bool realtime = std::filesystem::exists(realtime_front_path_)
        && std::filesystem::exists(realtime_decoder_path_);
    return std::filesystem::exists(config_path_) &&
           (std::filesystem::exists(onnx_path_) || std::filesystem::exists(pth_path_)
            || realtime);
}

bool RVCModel::load(const std::string& device, bool half) {
    if (loaded_) return true;
    if (!exists()) {
        spdlog::error("Model files missing for {}", model_id_);
        return false;
    }

    try {
        auto cfg = RVCModelConfig::from_json(config_path_);
        if (!cfg) return false;
        config_ = *cfg;

        const bool has_generator_asset = std::filesystem::exists(onnx_path_)
            || std::filesystem::exists(pth_path_);
        const bool has_realtime_assets = std::filesystem::exists(realtime_front_path_)
            && std::filesystem::exists(realtime_decoder_path_);
        const bool generator_loaded = has_generator_asset
            && load_generator(device, half);
        const bool realtime_loaded = has_realtime_assets
            && load_realtime_generator();
        if (!generator_loaded && !realtime_loaded) {
            spdlog::error("No usable Generator engine found for {}", model_id_);
            return false;
        }

        // 在 LoadModel 预载索引：热切到手动调参时不在推理块线程读盘。
        if (std::filesystem::exists(index_path_) && !load_index()) {
            return false;
        }

        // L2 塑形器为可选资产；有资产但加载失败则拒载。
        auto sculptor_engine_path = realtime_sculptor_path_;
        sculptor_engine_path.replace_extension(".engine");
        if ((std::filesystem::exists(realtime_sculptor_path_)
             || std::filesystem::exists(sculptor_engine_path)) && !load_sculptor()) {
            return false;
        }

        loaded_ = true;
        spdlog::info(
            "RVC model '{}' loaded (sr={}, emb={}, offline={}, realtime={}) on {}",
            model_id_, config_.sample_rate, config_.emb_channels,
            generator_loaded, realtime_loaded, device);
        return true;

    } catch (const std::exception& e) {
        spdlog::error("Failed to load RVC model {}: {}", model_id_, e.what());
        loaded_ = false;
        return false;
    }
}

bool RVCModel::load_generator([[maybe_unused]] const std::string& device,
                              [[maybe_unused]] bool half) {
    if (std::filesystem::exists(onnx_path_)) {
        spdlog::info("Loading generator: {}", onnx_path_.string());
        generator_engine_ = create_engine_(onnx_path_);
        return generator_engine_ && generator_engine_->loaded();
    }

    spdlog::error("No ONNX model at {}; .pth fallback requires libtorch which is "
                  "not supported", onnx_path_.string());
    return false;
}

bool RVCModel::load_realtime_generator() {
    spdlog::info("Loading realtime Generator front: {}", realtime_front_path_.string());
    auto front = create_engine_(realtime_front_path_);
    if (!front || !front->loaded()) return false;

    spdlog::info("Loading realtime Generator decoder: {}", realtime_decoder_path_.string());
    auto decoder = create_engine_(realtime_decoder_path_);
    if (!decoder || !decoder->loaded()) return false;

    if (!warmup_fixed_engine(
            *front, {"feats", "p_len", "pitch", "sid", "latent_noise"}, "z")
        || !warmup_fixed_engine(
            *decoder, {"z", "pitchf", "sid", "source_phase", "source_noise"},
            "audio")) {
        return false;
    }

    realtime_front_engine_ = std::move(front);
    realtime_decoder_engine_ = std::move(decoder);
    return true;
}

bool RVCModel::load_sculptor() {
    auto params = SculptorParams::from_json(sculptor_params_path_);
    if (!params) return false;
    sculptor_params_ = *params;

    spdlog::info("Loading realtime sculptor: {}", realtime_sculptor_path_.string());
    auto sculptor = create_engine_(realtime_sculptor_path_);
    if (!sculptor || !sculptor->loaded()) return false;

    const auto hubert_shape = sculptor->input_shape("hubert_upsampled");
    const auto intent_shape = sculptor->input_shape("intent_signals");
    const auto cond_shape = sculptor->input_shape("cond");
    const auto front_frames = derive_realtime_geometry().front_frames;
    const bool shape_ok = hubert_shape.size() == 3 && hubert_shape[0] == 1
        && hubert_shape[1] == static_cast<int64_t>(front_frames)
        && hubert_shape[2] == static_cast<int64_t>(config_.emb_channels)
        && intent_shape.size() == 3 && intent_shape[0] == 1
        && intent_shape[1] == static_cast<int64_t>(front_frames)
        && intent_shape[2] == 4
        && cond_shape.size() == 2 && cond_shape[0] == 1 && cond_shape[1] == 4;
    if (!shape_ok) {
        spdlog::error(
            "Sculptor engine shape mismatch for {}: hubert[{}] intent[{}] cond[{}] vs front_frames={}",
            model_id_, hubert_shape.size(), intent_shape.size(), cond_shape.size(),
            front_frames);
        return false;
    }
    if (!warmup_fixed_engine(*sculptor, {"hubert_upsampled", "intent_signals", "cond"},
                             "outputs", front_frames * (3 + config_.emb_channels))) {
        return false;
    }
    realtime_sculptor_engine_ = std::move(sculptor);
    spdlog::info(
        "Sculptor enabled for {} (gender={}, target_f0={}, std={}, softness={})",
        model_id_, sculptor_params_.gender, sculptor_params_.target_f0,
        sculptor_params_.target_f0_std, sculptor_params_.softness);
    return true;
}

bool RVCModel::load_index() {
    spdlog::info("Loading index: {}", index_path_.string());
    return index_.load(index_path_);
}

ModelManager::ModelManager(
    const std::filesystem::path& models_dir,
    const std::string& device,
    bool half,
    size_t cache_limit,
    std::vector<ModelEntry> registry,
    RVCModel::EngineFactory create_engine
) : models_dir_(models_dir)
  , registry_(std::move(registry))
  , device_(device)
  , half_(half)
  , create_engine_(std::move(create_engine))
  , cache_limit_(std::max(size_t{1}, cache_limit))
{
    if (!models_dir_.empty()) {
        std::filesystem::create_directories(models_dir_);
    }
}

size_t ModelManager::reload_registry(std::vector<ModelEntry> registry) {
    // 淘汰对象移到锁外析构，避免在持 mutex_ 期间释放 TensorRT/ONNX 引擎资源。
    std::vector<std::shared_ptr<RVCModel>> evicted;
    size_t entry_count = 0;
    size_t cached_count = 0;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        registry_ = std::move(registry);

        for (auto it = models_.begin(); it != models_.end(); ) {
            const std::string& id = it->first;
            // 正在被 current_model_id_ 或外部 shared_ptr（活动流 worker / 正在加载）持有的模型绝不卸载。
            if (id == current_model_id_ || it->second.use_count() != 1) {
                ++it;
                continue;
            }
            bool should_evict = false;
            if (!registry_.empty()) {
                const auto reg_it = std::find_if(
                    registry_.begin(), registry_.end(),
                    [&](const ModelEntry& entry) { return entry.id == id; });
                should_evict = (reg_it == registry_.end())
                    || (reg_it->path != it->second->model_dir());
            } else {
                should_evict = models_dir_.empty()
                    || (it->second->model_dir() != (models_dir_ / id));
            }
            if (should_evict) {
                spdlog::info("Evicting stale idle RVC model after registry reload: {}", id);
                evicted.push_back(std::move(it->second));
                last_used_.erase(id);
                it = models_.erase(it);
            } else {
                ++it;
            }
        }

        entry_count = registry_.size();
        cached_count = models_.size();
    }

    spdlog::info("RVC model registry reloaded ({} entries, {} cached)",
                 entry_count, cached_count);
    return entry_count;
}

std::vector<std::map<std::string, std::string>> ModelManager::list_models() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<std::map<std::string, std::string>> result;

    if (!registry_.empty()) {
        for (const auto& entry : registry_) {
            auto model = std::make_shared<RVCModel>(entry.id, entry.path);
            result.push_back({
                {"id", entry.id},
                {"exists", model->exists() ? "true" : "false"},
                {"loaded", models_.count(entry.id) && models_.at(entry.id)->loaded() ? "true" : "false"},
                {"current", (entry.id == current_model_id_) ? "true" : "false"},
            });
        }
    } else {
        if (!std::filesystem::exists(models_dir_)) return result;
        for (const auto& entry : std::filesystem::directory_iterator(models_dir_)) {
            if (!entry.is_directory()) continue;
            auto model = std::make_shared<RVCModel>(
                entry.path().filename().string(), entry.path()
            );
            result.push_back({
                {"id", model->id()},
                {"exists", model->exists() ? "true" : "false"},
                {"loaded", models_.count(model->id()) && models_.at(model->id())->loaded() ? "true" : "false"},
                {"current", (model->id() == current_model_id_) ? "true" : "false"},
            });
        }
    }
    std::sort(result.begin(), result.end(), [](const auto& left, const auto& right) {
        return left.at("id") < right.at("id");
    });
    return result;
}

std::shared_ptr<RVCModel> ModelManager::get_model_locked(
    const std::string& model_id,
    std::vector<std::shared_ptr<RVCModel>>& evicted) {
    // 先按当前有效注册表解析并校验目标目录：非空时严格查表，空时回退 models_dir 并拦路径穿越。
    std::filesystem::path model_dir;
    if (!registry_.empty()) {
        for (const auto& entry : registry_) {
            if (entry.id == model_id) {
                model_dir = entry.path;
                break;
            }
        }
        if (!model_dir.empty()) {
            std::error_code error;
            if (!std::filesystem::is_directory(model_dir, error)) {
                model_dir.clear();
            }
        }
    } else if (!models_dir_.empty()) {
        std::filesystem::path candidate = models_dir_ / model_id;
        std::error_code error;
        if (std::filesystem::is_directory(candidate, error)) {
            const auto root = std::filesystem::weakly_canonical(models_dir_, error);
            if (!error) {
                const auto resolved = std::filesystem::weakly_canonical(candidate, error);
                if (!error) {
                    const std::string root_text = root.generic_string();
                    const std::string resolved_text = resolved.generic_string();
                    if (resolved_text.compare(0, root_text.size(), root_text) == 0
                        && (resolved_text.size() == root_text.size()
                            || resolved_text[root_text.size()] == '/')) {
                        model_dir = std::move(candidate);
                    } else {
                        spdlog::warn("Rejected model id outside models directory: {}", model_id);
                    }
                }
            }
        }
    }

    // 不在当前有效注册表或目标目录不存在：不得返回滞留缓存；
    // 若缓存项已空闲则移入 evicted 以便锁外析构，绝不触碰 current_model_id_ 或外部持有项。
    if (model_dir.empty()) {
        auto it = models_.find(model_id);
        if (it != models_.end()
            && model_id != current_model_id_
            && it->second.use_count() == 1) {
            spdlog::info("Evicting stale idle RVC model: {}", model_id);
            evicted.push_back(std::move(it->second));
            last_used_.erase(model_id);
            models_.erase(it);
        }
        return nullptr;
    }

    auto it = models_.find(model_id);
    if (it != models_.end()) {
        if (it->second->model_dir() == model_dir) {
            last_used_[model_id] = ++access_sequence_;
            return it->second;
        }
        // 路径已变更：若仍为 current_model_id_ 保持现有保护，避免加载完成前让
        // current_model() 指向未加载实例；非 current 则替换为指向新路径的实例，
        // 旧对象移入 evicted（外部若仍持有则继续存活，绝不中断活动流）。
        if (model_id == current_model_id_) {
            last_used_[model_id] = ++access_sequence_;
            return it->second;
        }
        evicted.push_back(std::move(it->second));
        auto model = std::make_shared<RVCModel>(model_id, model_dir, create_engine_);
        it->second = model;
        last_used_[model_id] = ++access_sequence_;
        return model;
    }

    auto model = std::make_shared<RVCModel>(model_id, model_dir, create_engine_);
    models_[model_id] = model;
    last_used_[model_id] = ++access_sequence_;
    return model;
}

std::shared_ptr<RVCModel> ModelManager::get_model(const std::string& model_id) {
    std::vector<std::shared_ptr<RVCModel>> evicted;
    std::shared_ptr<RVCModel> model;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        model = get_model_locked(model_id, evicted);
        trim_cache_locked(cache_limit_, evicted);
    }
    return model;
}

bool ModelManager::load_model(const std::string& model_id) {
    // 串行加载权重。目录、缓存和当前模型的读取使用另一把短时锁。
    std::lock_guard<std::mutex> loading(load_mutex_);
    std::shared_ptr<RVCModel> model;
    {
        std::vector<std::shared_ptr<RVCModel>> evicted;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            model = get_model_locked(model_id, evicted);
            // 加载新模型前淘汰旧 current（空闲切换已释放 inferencer），避免新旧
            // 模型同时占用 GPU；随后把空闲缓存压到 limit-1，给新模型留一个槽位。
            // 正在加载的模型由局部 shared_ptr 持有，不会被选为淘汰对象。
            if (model && !model->loaded()) {
                const std::string previous = current_model_id_;
                current_model_id_.clear();
                if (!previous.empty()) {
                    auto it = models_.find(previous);
                    if (it != models_.end() && it->second.use_count() == 1) {
                        spdlog::info("Evicting idle RVC model: {}", previous);
                        evicted.push_back(std::move(it->second));
                        last_used_.erase(previous);
                        models_.erase(it);
                    }
                }
                trim_cache_locked(cache_limit_ - 1, evicted);
                if (!previous.empty() && models_.count(previous)) {
                    current_model_id_ = previous;
                }
            }
        }
        // 在锁外、model->load() 分配新引擎前释放旧引擎。
    }
    if (!model) {
        spdlog::error("Model {} not found", model_id);
        return false;
    }
    const bool success = model->load(device_, half_);
    {
        std::vector<std::shared_ptr<RVCModel>> evicted;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (success) {
                current_model_id_ = model_id;
            } else {
                auto it = models_.find(model_id);
                if (it != models_.end()) {
                    evicted.push_back(std::move(it->second));
                    models_.erase(it);
                }
                last_used_.erase(model_id);
            }
            trim_cache_locked(cache_limit_, evicted);
        }
    }
    return success;
}

void ModelManager::trim_cache_locked(
    size_t limit,
    std::vector<std::shared_ptr<RVCModel>>& evicted) {
    while (models_.size() > limit) {
        auto victim = models_.end();
        for (auto candidate = models_.begin(); candidate != models_.end(); ++candidate) {
            // 推理或调用方持有的模型继续存活，不卸载其执行上下文。
            if (candidate->first == current_model_id_ || candidate->second.use_count() != 1) continue;
            if (victim == models_.end() || last_used_.at(candidate->first) < last_used_.at(victim->first)) {
                victim = candidate;
            }
        }
        if (victim == models_.end()) break;
        spdlog::info("Evicting idle RVC model: {}", victim->first);
        evicted.push_back(std::move(victim->second));
        last_used_.erase(victim->first);
        models_.erase(victim);
    }
}

void ModelManager::trim_cache() {
    std::vector<std::shared_ptr<RVCModel>> evicted;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        trim_cache_locked(cache_limit_, evicted);
    }
}

void ModelManager::unload_all() {
    // 淘汰对象移到锁外析构，避免在持 load_mutex_ / mutex_ 期间释放引擎资源。
    std::vector<std::shared_ptr<RVCModel>> evicted;
    {
        std::lock_guard<std::mutex> loading(load_mutex_);
        std::lock_guard<std::mutex> lock(mutex_);
        current_model_id_.clear();
        evicted.reserve(models_.size());
        for (auto& [id, model] : models_) {
            evicted.push_back(std::move(model));
        }
        models_.clear();
        last_used_.clear();
    }
    if (!evicted.empty()) {
        spdlog::info("Unloaded {} cached RVC model(s)", evicted.size());
    }
}

size_t ModelManager::cached_model_count() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return models_.size();
}

std::shared_ptr<RVCModel> ModelManager::current_model() const {
    std::lock_guard<std::mutex> lock(mutex_);
    if (current_model_id_.empty()) return nullptr;
    auto it = models_.find(current_model_id_);
    if (it != models_.end()) return it->second;
    return nullptr;
}

} // namespace rvc
