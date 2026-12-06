// stream_session.cpp — SPEC-03/13 九命令服务端实现（见头文件说明）
#include "control/stream_session.h"

#include <chrono>
#include <cmath>
#include <limits>
#include <optional>
#include <unordered_set>
#include <utility>

#include <poll.h>
#include <sys/socket.h>

#include <spdlog/spdlog.h>

#include "mozart/ctl.h"
#include "rvc/audio_worker.hpp"
#include "rvc/file_worker.hpp"
#include "rvc/inferencer.hpp"
#include "rvc/realtime_geometry.hpp"
#include "rvc/sculptor.hpp"
#include "transport/unix_dgram_stream.h"

namespace rvc {

namespace {

// 连接内接收轮询与空闲断开：空闲 30 s 断开对齐 daemon 侧纪律（SPEC-04）。
constexpr int kRecvPollMs = 1000;
constexpr int kIdleTimeoutMs = 30'000;

// 应答信封，字段与 core/src/ctl/schema.rs::Response 逐字段一致。
std::vector<uint8_t> to_bytes(const nlohmann::json& envelope) {
    const std::string text = envelope.dump();
    return {text.begin(), text.end()};
}

std::vector<uint8_t> ok_body(nlohmann::json data) {
    const nlohmann::json envelope = {
        {"status", "ok"}, {"code", MOZART_CTL_CODE_OK}, {"reason", ""},
        {"data", std::move(data)}};
    return to_bytes(envelope);
}

std::vector<uint8_t> error_body(const char* code, const std::string& reason) {
    const nlohmann::json envelope = {
        {"status", "error"}, {"code", code}, {"reason", reason},
        {"data", nullptr}};
    return to_bytes(envelope);
}

// 请求体解析：空体按空 JSON 对象（与桩一致）；坏 JSON 一律 InvalidArgument。
nlohmann::json parse_body(const std::vector<uint8_t>& body) {
    if (body.empty()) return nlohmann::json::object();
    return nlohmann::json::parse(body, nullptr, false);
}

// 空串发布为 JSON null；显式分派避免三元运算把 nullptr 转成 std::string。
nlohmann::json string_or_null(const std::string& value) {
    if (value.empty()) return nullptr;
    return value;
}

// StartStream 与 SetParams 共用会话参数解析与范围校验。
bool parse_rvc_parameters(const nlohmann::json& body, RvcParameters& parameters,
                          std::string& reason) {
    const char* missing = nullptr;
    if (!body.contains("pitch_shift") || !body.at("pitch_shift").is_number_integer())
        missing = "pitch_shift";
    else if (!body.contains("index_rate") || !body.at("index_rate").is_number())
        missing = "index_rate";
    else if (!body.contains("rms_mix_rate") || !body.at("rms_mix_rate").is_number())
        missing = "rms_mix_rate";
    else if (!body.contains("protect") || !body.at("protect").is_number())
        missing = "protect";
    else if (!body.contains("f0_method") || !body.at("f0_method").is_string())
        missing = "f0_method";
    if (missing) {
        reason = std::string("missing or malformed field: ") + missing;
        return false;
    }
    const int64_t pitch_shift = body.at("pitch_shift").get<int64_t>();
    if (pitch_shift < std::numeric_limits<int>::min()
        || pitch_shift > std::numeric_limits<int>::max()) {
        reason = "parameter out of range: pitch_shift";
        return false;
    }
    parameters.f0_method = body.at("f0_method").get<std::string>();
    parameters.pitch_shift = static_cast<int>(pitch_shift);
    parameters.index_rate = body.at("index_rate").get<double>();
    parameters.rms_mix_rate = body.at("rms_mix_rate").get<double>();
    parameters.protect = body.at("protect").get<double>();
    if (const auto manual = body.find("manual_params"); manual != body.end()) {
        if (!manual->is_boolean()) {
            reason = "manual_params must be a boolean";
            return false;
        }
        parameters.manual_params = manual->get<bool>();
    }
    if (const char* bad = invalid_rvc_parameter(parameters)) {
        reason = std::string("parameter out of range: ") + bad;
        return false;
    }
    return true;
}

bool parse_optional_skip_silence(const nlohmann::json& body,
                                 std::optional<bool>& out,
                                 std::string& reason) {
    if (!body.contains("skip_silence")) {
        out.reset();
        return true;
    }
    if (!body.at("skip_silence").is_boolean()) {
        reason = "skip_silence must be a boolean";
        return false;
    }
    out = body.at("skip_silence").get<bool>();
    return true;
}

bool has_ascii_control_char(const std::string& value) {
    for (const unsigned char ch : value) {
        if (ch < 0x20 || ch == 0x7f) {
            return true;
        }
    }
    return false;
}

// 注册表 model_id 安全校验：非空、非 "."、不含路径分隔符 / ".." / ASCII 控制字符；
// 兼容历史手写 [[models]] 条目，同时拦截路径穿越与控制字符注入。
bool is_valid_registry_model_id(const std::string& id) {
    if (id.empty() || id == "." || id.find("..") != std::string::npos
        || has_ascii_control_char(id)) {
        return false;
    }
    return id.find('/') == std::string::npos && id.find('\\') == std::string::npos;
}

} // namespace

StreamSession::StreamSession(std::unique_ptr<SessionBackend> backend)
    : backend_(std::move(backend))
{}

StreamSession::~StreamSession() {
    shutdown();
}

std::vector<uint8_t> StreamSession::handle(const CtlMessage& message) {
    // 请求体是外部输入：在入口解析并校验一次，后续内部信任。
    const nlohmann::json body = parse_body(message.body);
    if (!body.is_object()) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                          "request body must be a JSON object");
    }

    switch (message.type) {
        case MOZART_CTL_RVC_HELLO: {
            // 帧级版本握手已在信封层完成；Hello 报告服务版本。
            return ok_body({{"version", kRvcVersion}});
        }
        case MOZART_CTL_RVC_LOAD_MODEL:
            return handle_load_model(body);
        case MOZART_CTL_RVC_LIST_MODELS: {
            // 只读清单：不加载、不持会话锁、不阻塞推理线程；
            // loaded 按当前模型 id 判定（SPEC-03）。
            const std::string current = backend_->current_model_id();
            nlohmann::json models = nlohmann::json::array();
            for (const auto& entry : backend_->list_models()) {
                models.push_back({{"id", entry.id},
                                  {"exists", entry.exists},
                                  {"loaded", entry.id == current}});
            }
            return ok_body({{"models", std::move(models)}});
        }
        case MOZART_CTL_RVC_START_STREAM:
            return handle_start_stream(body);
        case MOZART_CTL_RVC_SET_PARAMS:
            return handle_set_params(body);
        case MOZART_CTL_RVC_RELOAD_REGISTRY:
            return handle_reload_registry(body);
        case MOZART_CTL_RVC_CALIBRATE:
            if (message.body.empty()) {
                return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                                  "calibrate request body must be {}");
            }
            return handle_calibrate(body);
        case MOZART_CTL_RVC_UNLOAD_MODEL:
            return handle_unload_model(body);
        case MOZART_CTL_RVC_STOP_STREAM: {
            shutdown();
            return ok_body(nlohmann::json::object());
        }
        case MOZART_CTL_RVC_RESET_STREAM: {
            std::lock_guard<std::mutex> lock(mutex_);
            if (worker_) worker_->reset();
            return ok_body(nlohmann::json::object());
        }
        case MOZART_CTL_RVC_GET_STATUS: {
            std::lock_guard<std::mutex> lock(mutex_);
            nlohmann::json data;
            data["state"] = worker_ ? "streaming" : (model_id_.empty() ? "idle" : "loaded");
            data["model_id"] = string_or_null(model_id_);
            data["model_version"] = string_or_null(model_version_);
            data["capabilities"] = capabilities_;
            data["stream_kind"] = string_or_null(stream_kind_);
            data["manual_params"] = worker_ ? nlohmann::json(manual_params_) : nullptr;
            const WorkerStats stats = current_stats_locked();
            data["frames_in"] = stats.frames_in;
            data["frames_out"] = stats.frames_out;
            data["frames_dropped"] = stats.frames_dropped;
            data["blocks"] = stats.blocks;
            const auto put_ms = [&](const char* name, double value) {
                if (std::isnan(value)) {
                    data[name] = nullptr;
                } else {
                    data[name] = value;
                }
            };
            put_ms("inference_ms_last", stats.inference_ms_last);
            put_ms("inference_ms_avg", stats.inference_ms_avg);
            put_ms("inference_ms_p95", stats.inference_ms_p95);
            data["queue_depth"] = stats.queue_depth;
            data["last_error"] = string_or_null(
                stats.last_error.empty() ? last_error_ : stats.last_error);
            return ok_body(std::move(data));
        }
        default:
            return error_body(MOZART_CTL_CODE_UNKNOWN_COMMAND, "unknown command");
    }
}

std::vector<uint8_t> StreamSession::handle_load_model(
    const nlohmann::json& body) {
    if (!body.contains("model_id") || !body.at("model_id").is_string()) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                          "model_id must be a non-empty string");
    }
    const std::string model_id = body.at("model_id").get<std::string>();
    if (model_id.empty()) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                          "model_id must be a non-empty string");
    }
    std::lock_guard<std::mutex> op_lock(model_op_mutex_);
    bool idle = false;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (calibrating_) {
            return error_body(MOZART_CTL_CODE_BUSY, "calibration is active");
        }
        idle = !worker_;
    }
    std::string reason;
    const LoadResult result = backend_->load_model(model_id, idle, reason);
    if (result == LoadResult::NotFound) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT, reason);
    }
    if (result == LoadResult::Failed) {
        // 空闲切换已释放旧 inferencer：加载失败后旧模型不再可服务，
        // 清空会话状态，避免 GetStatus 继续报告旧模型已加载。
        if (idle) {
            std::lock_guard<std::mutex> lock(mutex_);
            model_id_.clear();
            model_version_.clear();
            capabilities_.clear();
            model_handle_ = 0;
            last_error_ = reason;
        }
        return error_body(MOZART_CTL_CODE_INFERENCE_FAILED, reason);
    }
    std::lock_guard<std::mutex> lock(mutex_);
    model_id_ = backend_->current_model_id();
    model_version_ = backend_->model_version();
    capabilities_ = backend_->capabilities();
    model_handle_ = ++next_handle_;
    last_error_.clear();
    spdlog::info("LoadModel '{}' ok (handle={}, version={}, capabilities={})",
                 model_id_, model_handle_, model_version_,
                 nlohmann::json(capabilities_).dump());
    nlohmann::json data;
    data["model_id"] = model_id_;
    data["model_version"] = model_version_;
    data["model_handle"] = model_handle_;
    data["capabilities"] = capabilities_;
    return ok_body(std::move(data));
}

std::vector<uint8_t> StreamSession::handle_unload_model(
    const nlohmann::json& body) {
    if (!body.empty()) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                          "unload_model request body must be {}");
    }
    std::lock_guard<std::mutex> op_lock(model_op_mutex_);
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (worker_ != nullptr || calibrating_) {
            return error_body(MOZART_CTL_CODE_BUSY,
                              calibrating_ ? "calibration is active"
                                           : "stream already active");
        }
        model_id_.clear();
        model_version_.clear();
        capabilities_.clear();
        model_handle_ = 0;
        last_error_.clear();
    }
    backend_->unload_all();
    spdlog::info("UnloadModel ok (state=idle)");
    return ok_body(nlohmann::json::object());
}

std::vector<uint8_t> StreamSession::handle_start_stream(
    const nlohmann::json& body) {
    // ---- 入口校验一次 ----
    const char* missing = nullptr;
    if (!body.contains("kind") || !body.at("kind").is_string()) missing = "kind";
    else if (!body.contains("model_handle") || !body.at("model_handle").is_number_unsigned())
        missing = "model_handle";
    if (missing) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                          std::string("missing or malformed field: ") + missing);
    }
    RvcParameters parameters;
    std::string param_error;
    if (!parse_rvc_parameters(body, parameters, param_error)) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT, param_error);
    }
    const std::string kind = body.at("kind").get<std::string>();
    if (kind != "realtime" && kind != "file") {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                          "kind must be realtime or file");
    }
    // kind=file 批处理选项（D1）：total_frames 必填正整数（u32 契约）；
    // realtime 忽略该字段。数据面复用配置默认 socket（SPEC-03 状态门控交接）。
    FileBatchOptions file_options;
    if (kind == "file") {
        if (!body.contains("total_frames")
            || !body.at("total_frames").is_number_unsigned()
            || body.at("total_frames").get<uint64_t>() == 0
            || body.at("total_frames").get<uint64_t>()
                   > std::numeric_limits<uint32_t>::max()) {
            return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                              "total_frames must be a positive integer (u32)");
        }
        file_options.total_frames =
            static_cast<uint32_t>(body.at("total_frames").get<uint64_t>());
        // total_samples 可选（缺省 0=不裁，向后兼容）：解码真实采样数，
        // 须为正且不超过满帧采样数，供 file worker 裁掉尾帧补零。
        if (body.contains("total_samples")) {
            if (!body.at("total_samples").is_number_unsigned()) {
                return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                                  "total_samples must be an unsigned integer");
            }
            const uint64_t total_samples = body.at("total_samples").get<uint64_t>();
            if (total_samples == 0
                || total_samples > static_cast<uint64_t>(file_options.total_frames)
                                       * MOZART_INPUT_SAMPLES) {
                return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                                  "total_samples must be in (0, total_frames*320]");
            }
            file_options.total_samples = total_samples;
        }
    }

    std::lock_guard<std::mutex> lock(mutex_);
    if (worker_ || calibrating_) {
        return error_body(MOZART_CTL_CODE_BUSY,
                          calibrating_ ? "calibration is active" : "stream already active");
    }
    if (model_id_.empty() || model_handle_ == 0) {
        return error_body(MOZART_CTL_CODE_NOT_LOADED, "load a model first");
    }
    const uint64_t requested_handle = body.at("model_handle").get<uint64_t>();
    if (requested_handle != model_handle_) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                          "model_handle does not match the loaded model");
    }
    const bool realtime = kind == "realtime";
    if (realtime && !backend_->supports_realtime()) {
        return error_body(MOZART_CTL_CODE_UNSUPPORTED,
                          "model has no realtime assets; refusing realtime stream");
    }
    if (!realtime && !backend_->supports_file()) {
        return error_body(MOZART_CTL_CODE_UNSUPPORTED,
                          "model has no offline generator; refusing file stream");
    }

    // 旋钮按 JSON 原始宽度解析，范围与整除由 validate_realtime_knobs 单点判定
    // （模数来自 StreamingRvc 的模型帧/契约帧网格），通过后再窄化到 u32：
    // 先窄化会让超大值回绕成合法值，绕过上限。
    RealtimeStreamOptions realtime_options;
    if (realtime) {
        uint64_t crossfade_ms = realtime_options.crossfade_ms;
        uint64_t sola_search_ms = realtime_options.sola_search_ms;
        uint64_t startup_delay_ms = realtime_options.startup_delay_ms;
        if (body.contains("crossfade_ms")) {
            if (!body.at("crossfade_ms").is_number_unsigned()) {
                return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                                  "crossfade_ms must be an unsigned integer");
            }
            crossfade_ms = body.at("crossfade_ms").get<uint64_t>();
        }
        if (body.contains("sola_search_ms")) {
            if (!body.at("sola_search_ms").is_number_unsigned()) {
                return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                                  "sola_search_ms must be an unsigned integer");
            }
            sola_search_ms = body.at("sola_search_ms").get<uint64_t>();
        }
        if (body.contains("startup_delay_ms")) {
            if (!body.at("startup_delay_ms").is_number_unsigned()) {
                return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                                  "startup_delay_ms must be an unsigned integer");
            }
            startup_delay_ms = body.at("startup_delay_ms").get<uint64_t>();
        }
        std::optional<bool> skip_silence;
        std::string skip_reason;
        if (!parse_optional_skip_silence(body, skip_silence, skip_reason)) {
            return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT, skip_reason);
        }
        if (skip_silence.has_value()) {
            realtime_options.skip_silence = *skip_silence;
        }
        const std::string invalid =
            validate_realtime_knobs(crossfade_ms, sola_search_ms, startup_delay_ms);
        if (!invalid.empty()) {
            return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT, invalid);
        }
        realtime_options.crossfade_ms = static_cast<uint32_t>(crossfade_ms);
        realtime_options.sola_search_ms = static_cast<uint32_t>(sola_search_ms);
        realtime_options.startup_delay_ms = static_cast<uint32_t>(startup_delay_ms);
    }

    std::string reason;
    auto worker = backend_->start_worker(realtime, parameters, file_options,
                                         realtime_options, reason);
    if (!worker) {
        last_error_ = reason;
        return error_body(MOZART_CTL_CODE_INTERNAL, reason);
    }
    worker_ = std::move(worker);
    stream_kind_ = kind;
    manual_params_ = parameters.manual_params;
    has_final_stats_ = false;
    last_error_.clear();
    spdlog::info("StartStream kind={} model={} handle={} manual_params={}", kind,
                 model_id_, model_handle_, parameters.manual_params);
    return ok_body({{"stream_kind", kind}});
}

std::vector<uint8_t> StreamSession::handle_set_params(
    const nlohmann::json& body) {
    RvcParameters parameters;
    std::string param_error;
    if (!parse_rvc_parameters(body, parameters, param_error)) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT, param_error);
    }
    std::optional<bool> skip_silence;
    std::string skip_error;
    if (!parse_optional_skip_silence(body, skip_silence, skip_error)) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT, skip_error);
    }

    std::string active_model_id;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (model_id_.empty() || model_handle_ == 0) {
            return error_body(MOZART_CTL_CODE_NOT_LOADED, "load a model first");
        }
        if (!worker_) {
            return error_body(MOZART_CTL_CODE_NOT_READY, "no active stream");
        }
        if (stream_kind_ != "realtime") {
            return error_body(MOZART_CTL_CODE_BUSY,
                              "cannot change parameters during an active file stream");
        }
        backend_->set_params(parameters);
        if (skip_silence.has_value()) {
            worker_->set_skip_silence(*skip_silence);
        }
        manual_params_ = parameters.manual_params;
        active_model_id = model_id_;
    }
    spdlog::info(
        "SetParams model={} pitch_shift={} index_rate={} rms_mix_rate={} protect={} f0_method={} manual_params={}",
        active_model_id, parameters.pitch_shift, parameters.index_rate,
        parameters.rms_mix_rate, parameters.protect, parameters.f0_method, parameters.manual_params);
    return ok_body(nlohmann::json::object());
}

std::vector<uint8_t> StreamSession::handle_reload_registry(
    const nlohmann::json& body) {
    // ---- 入口严格校验一次；校验失败绝不修改既有注册表 ----
    for (auto it = body.begin(); it != body.end(); ++it) {
        if (it.key() != "models") {
            return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                              "unknown field: " + it.key());
        }
    }
    const auto models_it = body.find("models");
    if (models_it == body.end() || !models_it->is_array()) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                          "models must be a JSON array");
    }

    std::vector<ModelEntry> entries;
    entries.reserve(models_it->size());
    std::unordered_set<std::string> seen_ids;
    seen_ids.reserve(models_it->size());

    for (const auto& item : *models_it) {
        if (!item.is_object()) {
            return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                              "each model entry must be a JSON object");
        }
        for (auto it = item.begin(); it != item.end(); ++it) {
            if (it.key() != "id" && it.key() != "path") {
                return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                                  "unknown model entry field: " + it.key());
            }
        }
        const auto id_it = item.find("id");
        const auto path_it = item.find("path");
        if (id_it == item.end() || !id_it->is_string()
            || path_it == item.end() || !path_it->is_string()) {
            return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                              "model entry requires string id and path");
        }
        std::string id = id_it->get<std::string>();
        std::string path = path_it->get<std::string>();
        if (!is_valid_registry_model_id(id)) {
            return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                              "invalid model id: " + id);
        }
        if (path.empty() || has_ascii_control_char(path)) {
            return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                              "model path must be a non-empty string without control characters");
        }
        if (!seen_ids.insert(id).second) {
            return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                              "duplicate model id: " + id);
        }
        entries.push_back(ModelEntry{std::move(id), "rvc",
                                     std::filesystem::path(std::move(path))});
    }

    // 不持会话快照锁、不调 shutdown()，绝不中断当前活动流。
    const size_t count = backend_->reload_registry(std::move(entries));
    spdlog::info("ReloadRegistry ok (count={})", count);
    return ok_body({{"count", static_cast<uint32_t>(count)}});
}

std::vector<uint8_t> StreamSession::handle_calibrate(const nlohmann::json& body) {
    if (!body.is_object() || !body.empty()) {
        return error_body(MOZART_CTL_CODE_INVALID_ARGUMENT,
                          "calibrate request body must be {}");
    }

    struct CalibratingGuard {
        std::mutex& mu;
        bool& flag;
        bool active = false;
        ~CalibratingGuard() {
            if (active) {
                std::lock_guard<std::mutex> lk(mu);
                flag = false;
            }
        }
    } guard{mutex_, calibrating_};

    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (model_id_.empty() || model_handle_ == 0) {
            return error_body(MOZART_CTL_CODE_NOT_LOADED, "no model loaded");
        }
        if (!backend_->has_synthesis_engine()) {
            return error_body(MOZART_CTL_CODE_NOT_READY,
                              "model has no synthesis engine");
        }
        if (worker_ != nullptr || calibrating_) {
            return error_body(MOZART_CTL_CODE_BUSY,
                              calibrating_ ? "calibration is already active"
                                           : "realtime or file worker is active");
        }
        calibrating_ = true;
        guard.active = true;
    }

    RvcCalibrateOutput result;
    std::string reason;
    const CalibrateStatus status = backend_->calibrate(result, reason);
    if (status == CalibrateStatus::Ok) {
        if (!calibrate_output_is_finite(result)) {
            return error_body(MOZART_CTL_CODE_INTERNAL,
                              "calibration produced non-finite output");
        }
        return ok_body(calibrate_output_to_json(result));
    }

    const char* code = MOZART_CTL_CODE_INTERNAL;
    switch (status) {
        case CalibrateStatus::Ok:
            break;
        case CalibrateStatus::InvalidArgument:
            code = MOZART_CTL_CODE_INVALID_ARGUMENT;
            break;
        case CalibrateStatus::NotLoaded:
            code = MOZART_CTL_CODE_NOT_LOADED;
            break;
        case CalibrateStatus::NotReady:
            code = MOZART_CTL_CODE_NOT_READY;
            break;
        case CalibrateStatus::Busy:
            code = MOZART_CTL_CODE_BUSY;
            break;
        case CalibrateStatus::InferenceFailed:
            code = MOZART_CTL_CODE_INFERENCE_FAILED;
            break;
        case CalibrateStatus::Unsupported:
            code = MOZART_CTL_CODE_UNSUPPORTED;
            break;
        case CalibrateStatus::Internal:
            code = MOZART_CTL_CODE_INTERNAL;
            break;
    }
    return error_body(code, reason.empty() ? "calibration failed" : reason);
}

WorkerStats StreamSession::current_stats_locked() const {
    // 调用方持 mutex_。活动流读实时快照；停流后返回最终计数缓存。
    if (worker_) return worker_->stats();
    if (has_final_stats_) return final_stats_;
    return WorkerStats{};
}

void StreamSession::shutdown() {
    std::unique_ptr<StreamWorker> worker;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        worker = std::move(worker_);
        // stream_kind 清空后其余命令立即看到「无流」；计数在下面对齐。
        stream_kind_.clear();
    }
    if (worker) {
        // 停流在锁外等待当前推理块（约 240 ms）；结束后再取快照，
        // GetStatus 在停流后查到的是包含最后一块的最终计数。
        worker->stop();
        const WorkerStats final_stats = worker->stats();
        std::lock_guard<std::mutex> lock(mutex_);
        final_stats_ = final_stats;
        has_final_stats_ = true;
    }
    worker.reset();
}

void StreamSession::serve(CtlListener& listener, const std::atomic<bool>& stop) {
    while (!stop.load(std::memory_order_relaxed)) {
        auto connection = listener.accept(stop);
        if (!connection) break;
        // 连接逐个服务：daemon 持单连接每秒轮询（SPEC-03/04）。
        int idle_ms = 0;
        while (!stop.load(std::memory_order_relaxed)) {
            CtlMessage message;
            const CtlRecv status = connection->recv(message, kRecvPollMs);
            if (status == CtlRecv::Timeout) {
                idle_ms += kRecvPollMs;
                if (idle_ms >= kIdleTimeoutMs) break;
                continue;
            }
            if (status == CtlRecv::Closed) break;
            if (status == CtlRecv::ProtocolError) {
                spdlog::warn("rvc control: malformed frame, closing connection");
                break;
            }
            if (status == CtlRecv::VersionError) {
                // 版本握手不兼容：拒绝并断链（SPEC-03）。
                const auto reply = error_body(
                    MOZART_CTL_CODE_UNSUPPORTED,
                    "control protocol version mismatch; expected "
                        + std::to_string(MOZART_CTL_VERSION));
                connection->send(message.type, message.request_id,
                                 reply.data(), reply.size());
                break;
            }
            idle_ms = 0;
            const auto reply = handle(message);
            if (!connection->send(message.type, message.request_id,
                                  reply.data(), reply.size())) {
                break;
            }
        }
    }
    shutdown();
}

// ---- 生产后端与 worker ----

namespace {

// StreamWorker 生产实现：持有数据面流与 AudioWorker（生命周期与流绑定）。
class PumpStreamWorker final : public StreamWorker {
public:
    PumpStreamWorker(std::unique_ptr<UnixDgramStream> stream,
                     std::unique_ptr<AudioWorker> worker)
        : stream_(std::move(stream)), worker_(std::move(worker)) {}

    void stop() override {
        // 次序照旧：close stream（解除 ReadFrame 阻塞）→ join inference → join worker。
        worker_->stop();
    }

    void reset() override { worker_->reset_stream(); }

    void set_skip_silence(bool skip) override { worker_->set_skip_silence(skip); }

    WorkerStats stats() override {
        const AudioWorker::StreamStats s = worker_->get_stream_stats();
        const DgramStreamStats transport = stream_->stats();
        WorkerStats out;
        out.frames_in = s.frames_in;
        out.frames_out = s.frames_out;
        out.frames_dropped = transport.recv_dropped + transport.send_dropped;
        out.blocks = s.blocks;
        out.inference_ms_last = s.inference_ms_last;
        out.inference_ms_avg = s.inference_ms_avg;
        out.inference_ms_p95 = s.inference_ms_p95;
        out.queue_depth = s.queue_depth_frames;
        out.last_error = s.last_error;
        report_size_mismatch(transport, size_mismatch_reported_, out.last_error);
        return out;
    }

private:
    std::unique_ptr<UnixDgramStream> stream_;
    std::unique_ptr<AudioWorker> worker_;
    bool size_mismatch_reported_ = false;   // stats() 只由控制线程调用（持 mutex_）
};

// StreamWorker 文件实现：持有数据面流（阻塞发送）与 FileWorker。
// 批处理发完线程自行退出，但流句柄保留到 StopStream（GetStatus 仍报
// streaming，daemon 读完输出帧后停流）。
class FileStreamWorker final : public StreamWorker {
public:
    FileStreamWorker(std::unique_ptr<UnixDgramStream> stream,
                     std::unique_ptr<FileWorker> worker)
        : stream_(std::move(stream)), worker_(std::move(worker)) {}

    void stop() override {
        // 次序照旧：置取消 + close stream（解除攒帧/发送阻塞）→ join worker。
        worker_->stop();
    }

    void reset() override {
        // ResetStream 是流式断续语义；整段批处理无环可清，空操作。
    }

    WorkerStats stats() override {
        const FileWorker::Stats s = worker_->stats();
        const DgramStreamStats transport = stream_->stats();
        WorkerStats out;
        out.frames_in = s.frames_in;
        out.frames_out = s.frames_out;
        out.frames_dropped = transport.recv_dropped + transport.send_dropped;
        out.blocks = s.blocks;
        out.inference_ms_last = s.inference_ms_last;
        out.inference_ms_avg = s.inference_ms_avg;
        out.inference_ms_p95 = s.inference_ms_p95;
        out.queue_depth = 0;   // 整段批处理无输出环
        out.last_error = s.last_error;
        report_size_mismatch(transport, size_mismatch_reported_, out.last_error);
        return out;
    }

private:
    std::unique_ptr<UnixDgramStream> stream_;
    std::unique_ptr<FileWorker> worker_;
    bool size_mismatch_reported_ = false;   // stats() 只由控制线程调用（持 mutex_）
};

} // namespace

InferenceBackend::InferenceBackend(const InferenceBackendConfig& config)
    : config_(config) {
    // hubert 传裸路径，rmvpe 与实时资产传 optional（RealRVCPipeline 契约）；
    // 配置为空保持 nullopt，不在此处二次包装。
    std::optional<std::filesystem::path> rmvpe;
    std::optional<std::filesystem::path> realtime_hubert;
    std::optional<std::filesystem::path> realtime_rmvpe;
    if (!config_.rmvpe_path.empty()) rmvpe = config_.rmvpe_path;
    if (!config_.realtime_hubert_path.empty()) realtime_hubert = config_.realtime_hubert_path;
    if (!config_.realtime_rmvpe_path.empty()) realtime_rmvpe = config_.realtime_rmvpe_path;

    models_ = std::make_shared<ModelManager>(
        config_.models_dir, config_.device, config_.half, config_.cache_limit,
        config_.models,
        config_.engine_factory ? config_.engine_factory
                               : RVCModel::EngineFactory(make_engine));
    pipeline_ = std::make_unique<RealRVCPipeline>(
        models_, config_.hubert_path, rmvpe,
        MOZART_INPUT_SAMPLE_RATE, MOZART_OUTPUT_SAMPLE_RATE,
        config_.device, config_.half, RvcMockConfig{}, RvcParameters{},
        realtime_hubert, realtime_rmvpe, config_.feature_extractor);
    spdlog::info("rvc inference backend ready (models_dir={})",
                 config_.models_dir.string());
}

LoadResult InferenceBackend::load_model(const std::string& model_id,
                                          bool idle, std::string& reason) {
    // 存在性与路径解析归 ModelManager（注册表优先，空时回退 models_dir），
    // 入口不硬拼 models_dir/<id>，避免架空注册表 path（SPEC-03）。
    // get_model 未知 id 回 nullptr → NotFound（请求错误），与加载失败区分；
    // 它只构造模型对象，不加载引擎。
    if (!models_->get_model(model_id)) {
        reason = "model not found: " + model_id;
        return LoadResult::NotFound;
    }
    // 空闲切换先释放旧 inferencer，使旧模型可在新引擎分配前淘汰
    //（8 GB 设备上两个大模型同时驻留会触发 TRT OOM 回退 ONNX）。
    // 流活动或目标已是当前模型时保持旧 inferencer。
    if (idle && pipeline_->current_model_id() != model_id) {
        pipeline_->release_inferencer();
    }
    if (!pipeline_->switch_model(model_id)) {
        reason = "model load failed: " + model_id + " (see log for details)";
        return LoadResult::Failed;
    }
    return LoadResult::Ok;
}

void InferenceBackend::unload_all() {
    pipeline_->unload_all();
}

std::string InferenceBackend::current_model_id() const {
    const auto model = models_->current_model();
    return model ? model->id() : std::string{};
}

std::string InferenceBackend::model_version() const {
    const auto model = models_->current_model();
    return model ? model->config().version : std::string{};
}

std::vector<std::string> InferenceBackend::capabilities() const {
    std::vector<std::string> result;
    if (supports_realtime()) result.push_back("realtime");
    if (supports_file()) result.push_back("file");
    // 广播资产能力；是否使用塑形器由会话参数决定。
    // 状态接口需可查询，供控制台与验收对比无塑形链路。
    const auto model = models_->current_model();
    if (model && model->loaded() && model->has_sculptor()) {
        result.push_back("sculptor");
    }
    return result;
}

std::vector<ModelListing> InferenceBackend::list_models() const {
    // ModelManager 目录扫描（其内部锁只保护缓存表，不占推理线程）。
    std::vector<ModelListing> result;
    for (const auto& entry : models_->list_models()) {
        result.push_back({entry.at("id"), entry.at("exists") == "true"});
    }
    return result;
}

size_t InferenceBackend::reload_registry(std::vector<ModelEntry> entries) {
    return models_->reload_registry(std::move(entries));
}

bool InferenceBackend::supports_realtime() const {
    return pipeline_->supports_realtime_streaming();
}

bool InferenceBackend::supports_file() const {
    // kind=file 需要离线 Generator；整段批处理由 FileWorker 走现有离线
    // 推理路径（整段一次过或 2 s 滑窗由 inferencer 按引擎形状决定）。
    const auto model = models_->current_model();
    return model && model->loaded() && model->has_generator();
}

bool InferenceBackend::has_synthesis_engine() const {
    const auto model = models_->current_model();
    return model && model->loaded()
        && (model->has_realtime_generator() || model->has_generator());
}

CalibrateStatus InferenceBackend::calibrate(
    RvcCalibrateOutput& out, std::string& reason
) {
    const auto model = models_->current_model();
    if (!model || !model->loaded()) {
        reason = "no model loaded";
        return CalibrateStatus::NotLoaded;
    }
    if (!model->has_realtime_generator() && !model->has_generator()) {
        reason = "model has no synthesis engine";
        return CalibrateStatus::NotReady;
    }

    const auto sculptor = SculptorParams::from_json_strict(
        model->sculptor_params_path(), reason);
    if (!sculptor) {
        return CalibrateStatus::NotReady;
    }

    if (config_.input_socket.empty()) {
        reason = "rvc input_socket is not configured";
        return CalibrateStatus::NotReady;
    }

    std::vector<float> pcm_16k;
    if (!capture_dry_frames(config_.input_socket,
                            kCalibrateTargetFrames,
                            kCalibrateCaptureTimeoutMs,
                            config_.queue_frames,
                            pcm_16k,
                            reason)) {
        return CalibrateStatus::NotReady;
    }

    const auto extractor = pipeline_->feature_extractor();
    if (!extractor) {
        reason = "feature extractor is unavailable";
        return CalibrateStatus::Internal;
    }

    CalibrationEngineOps ops;
    ops.extract_f0_100hz = [extractor](const std::vector<float>& audio_hpf) {
        return extractor->extract_f0(audio_hpf, kRealtimeInputSampleRate, "rmvpe");
    };
    ops.extract_features_50hz = [extractor](const std::vector<float>& audio_hpf) {
        return extractor->extract_features(audio_hpf, kRealtimeInputSampleRate);
    };
    ops.synthesize = [model](const std::vector<float>& feats_100hz,
                             const std::vector<float>& pitchf_100hz,
                             const std::vector<int64_t>& pitch_100hz) {
        return RVCInferencer::synthesize_calibration_audio(
            *model, feats_100hz, pitchf_100hz, pitch_100hz);
    };

    return run_calibration(
        pcm_16k.data(), pcm_16k.size(),
        *sculptor, &model->index(),
        model->config().sample_rate, model->config().emb_channels,
        ops, out, reason);
}

std::unique_ptr<StreamWorker> InferenceBackend::start_worker(
    bool realtime, const RvcParameters& params,
    const FileBatchOptions& file_options,
    const RealtimeStreamOptions& realtime_options,
    std::string& reason) {
    // 会话参数初始值随 StartStream 下发（SPEC-03），运行中可经 SetParams 热更。
    pipeline_->set_parameters(params);
    try {
        // 数据面复用配置默认 socket（SPEC-03「复用帧数据面 / 切换时交接绑定」）：
        // 实时由 pre 绑定输出 socket；文件期间 pre 经 PRE_SET_FILE_MODE 暂停
        // 发送并释放输出 socket，daemon 接管同一对 socket。C++ 对对端无感知，
        // 只绑定/连接配置路径，实时/文件互斥由 daemon 状态机保证。
        auto stream = std::make_unique<UnixDgramStream>(
            config_.input_socket, config_.output_socket, config_.queue_frames,
            /*blocking_send=*/!realtime);
        if (!realtime) {
            FileWorker::Config worker_config;
            worker_config.total_frames = file_options.total_frames;
            worker_config.total_samples = file_options.total_samples;
            auto worker = std::make_unique<FileWorker>(*stream, *pipeline_,
                                                       worker_config);
            worker->start();
            return std::make_unique<FileStreamWorker>(std::move(stream),
                                                      std::move(worker));
        }
        AudioWorker::Config worker_config;
        worker_config.realtime_kind = true;
        worker_config.skip_silence = realtime_options.skip_silence;
        worker_config.crossfade_ms = realtime_options.crossfade_ms;
        worker_config.sola_search_ms = realtime_options.sola_search_ms;
        worker_config.realtime_playout_delay_ms = realtime_options.startup_delay_ms;
        auto worker = std::make_unique<AudioWorker>(*stream, *pipeline_,
                                                    worker_config);
        worker->start();
        return std::make_unique<PumpStreamWorker>(std::move(stream),
                                                   std::move(worker));
    } catch (const std::exception& error) {
        reason = std::string("start stream worker: ") + error.what();
        return nullptr;
    }
}

void InferenceBackend::set_params(const RvcParameters& params) {
    pipeline_->set_parameters(params);
}

} // namespace rvc
