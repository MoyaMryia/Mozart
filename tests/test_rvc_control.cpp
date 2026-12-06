// test_rvc_control.cpp — StreamSession 九命令语义单测（无 GPU 依赖）
// ============================================================================
// 用桩后端（SessionBackend seam）与真实 ModelManager/InferenceBackend 覆盖控制面契约：
//   1. Hello 版本报告与请求体校验
//   2. LoadModel 三态：NotFound→InvalidArgument / Failed→InferenceFailed / 成功
//   3. StartStream：NotLoaded / 参数边界 / 句柄校验 / Busy / 能力不足拒绝；
//      kind=file 的 total_frames / output_socket 入口校验（D1/D2）；
//      [rvc.realtime] 四旋钮的默认值、透传、上限、整除与类型校验
//   4. ListModels：清单字段与 loaded 按当前模型 id 判定；真实 ModelManager
//      目录扫描与 LoadModel 注册表路径解析（InferenceBackend，无 GPU）
//   5. GetStatus：流式与停流后的原子快照字段（字段名 = RvcStatus 契约）
//   6. StopStream 幂等、ResetStream 断续重置透传
//   7. ReloadRegistry：热新增、热移除、路径变更、活动流无中断、非法请求体拒载，
//      以及真实 ModelManager 缓存清理与 current_model/shared_ptr 活跃保护
//   8. 线上往返：应答信封回显 type/request_id；版本不兼容拒绝并断链；
//      坏帧断链；未知命令 UnknownCommand
#include "control/stream_session.h"

#include <atomic>
#include <chrono>
#include <cmath>
#include <cstring>
#include <cstdio>
#include <filesystem>
#include <fstream>
#include <memory>
#include <string>
#include <thread>
#include <vector>

#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include "mozart/ctl.h"

using namespace rvc;

namespace {

int g_fail = 0;
#define CHECK(cond, msg) do { \
    if (cond) std::printf("  ok  %s\n", msg); \
    else { std::printf("  FAIL %s\n", msg); ++g_fail; } } while (0)

// ---- 桩后端 ----
// StopStream 后 StreamSession 会销毁 worker；stop/reset 的观测走后端侧
// 原子计数器，不回读已销毁的 worker 对象（悬垂指针）。
struct FakeBackend;

struct FakeWorker : StreamWorker {
    explicit FakeWorker(FakeBackend& owner) : owner_(owner) {}

    void stop() override;
    void reset() override;
    void set_skip_silence(bool skip) override;
    WorkerStats stats() override;

private:
    FakeBackend& owner_;
};

struct FakeBackend : SessionBackend {
    std::string loaded_model;
    bool allow_realtime = true;
    bool allow_file = true;
    bool fail_start = false;
    std::atomic<int> stop_calls{0};
    std::atomic<int> reset_calls{0};
    std::atomic<int> set_params_calls{0};
    std::atomic<int> skip_silence_calls{0};
    std::atomic<int> reload_calls{0};
    std::atomic<int> unload_calls{0};
    std::atomic<int> calibrate_calls{0};
    std::atomic<int> calibrate_delay_ms{0};
    CalibrateStatus calibrate_status = CalibrateStatus::Ok;
    RvcCalibrateOutput calibrate_output{
        4, 0.5, 0.15, 0.25,
        {185.07, 228.0, 158, 1.58, -2.39, -49.59, 26.33, true}
    };
    std::string calibrate_reason;
    bool last_skip_silence = true;
    std::vector<ModelListing> listing{{"alpha", true}, {"beta", false}};
    std::vector<ModelEntry> last_reloaded;

    LoadResult load_model(const std::string& model_id, bool, std::string& reason) override {
        if (model_id == "missing") {
            reason = "model directory not found: missing";
            return LoadResult::NotFound;
        }
        if (model_id == "broken") {
            reason = "engine load failed";
            return LoadResult::Failed;
        }
        loaded_model = model_id;
        return LoadResult::Ok;
    }
    void unload_all() override {
        loaded_model.clear();
        unload_calls.fetch_add(1);
    }
    std::string current_model_id() const override { return loaded_model; }
    std::string model_version() const override { return "v9"; }
    std::vector<std::string> capabilities() const override {
        std::vector<std::string> caps;
        if (allow_realtime) caps.push_back("realtime");
        if (allow_file) caps.push_back("file");
        return caps;
    }
    std::vector<ModelListing> list_models() const override { return listing; }
    size_t reload_registry(std::vector<ModelEntry> entries) override {
        reload_calls.fetch_add(1);
        last_reloaded = entries;
        listing.clear();
        for (const auto& entry : entries) {
            listing.push_back({entry.id, true});
        }
        return last_reloaded.size();
    }
    bool supports_realtime() const override { return allow_realtime; }
    bool supports_file() const override { return allow_file; }
    std::unique_ptr<StreamWorker> start_worker(
        bool realtime, const RvcParameters& params,
        const FileBatchOptions& file_options,
        const RealtimeStreamOptions& realtime_options,
        std::string& reason) override {
        if (fail_start) {
            reason = "bind failed";
            return nullptr;
        }
        last_params = params;
        last_realtime = realtime;
        last_file_options = file_options;
        last_realtime_options = realtime_options;
        return std::make_unique<FakeWorker>(*this);
    }
    void set_params(const RvcParameters& params) override {
        last_params = params;
        set_params_calls.fetch_add(1);
    }
    CalibrateStatus calibrate(RvcCalibrateOutput& out, std::string& reason) override {
        calibrate_calls.fetch_add(1);
        const int delay = calibrate_delay_ms.load();
        if (delay > 0) {
            std::this_thread::sleep_for(std::chrono::milliseconds(delay));
        }
        if (calibrate_status == CalibrateStatus::Ok) {
            out = calibrate_output;
            reason.clear();
        } else {
            reason = calibrate_reason.empty() ? "simulated calibrate failure" : calibrate_reason;
        }
        return calibrate_status;
    }
    RvcParameters last_params{};
    bool last_realtime = false;
    FileBatchOptions last_file_options{};
    RealtimeStreamOptions last_realtime_options{};
};

void FakeWorker::stop() { owner_.stop_calls.fetch_add(1); }
void FakeWorker::reset() { owner_.reset_calls.fetch_add(1); }
void FakeWorker::set_skip_silence(bool skip) {
    owner_.last_skip_silence = skip;
    owner_.skip_silence_calls.fetch_add(1);
}
WorkerStats FakeWorker::stats() {
    WorkerStats out{};
    out.frames_in = 10;
    out.frames_out = 9;
    out.frames_dropped = 1;
    out.blocks = 2;
    out.queue_depth = 3;
    return out;
}

// ---- 应答解析 ----
struct Reply {
    std::string status;
    std::string code;
    std::string reason;
    nlohmann::json data;
};

Reply parse_reply(const std::vector<uint8_t>& bytes) {
    const auto envelope = nlohmann::json::parse(bytes, nullptr, false);
    return {envelope.at("status").get<std::string>(),
            envelope.at("code").get<std::string>(),
            envelope.at("reason").get<std::string>(),
            envelope.at("data")};
}

nlohmann::json start_body(uint64_t handle) {
    return {
        {"kind", "realtime"},
        {"model_handle", handle},
        {"pitch_shift", 0},
        {"index_rate", 0.0},
        {"rms_mix_rate", 1.0},
        {"protect", 0.33},
        {"f0_method", "rmvpe"},
    };
}

std::vector<uint8_t> to_bytes(const nlohmann::json& value) {
    const std::string text = value.dump();
    return {text.begin(), text.end()};
}

CtlMessage make_message(uint16_t type, const nlohmann::json& body) {
    CtlMessage message;
    message.type = type;
    message.request_id = 7;
    message.body = to_bytes(body);
    return message;
}

// ---- 线上客户端（裸 socket，覆盖 ctl_link 服务端）----
int connect_client(const std::filesystem::path& path) {
    const int fd = ::socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
    sockaddr_un addr{};
    addr.sun_family = AF_UNIX;
    std::strncpy(addr.sun_path, path.c_str(), sizeof(addr.sun_path) - 1);
    socklen_t len = static_cast<socklen_t>(
        offsetof(sockaddr_un, sun_path) + path.native().size() + 1);
    if (::connect(fd, reinterpret_cast<const sockaddr*>(&addr), len) != 0) {
        std::perror("connect");
        std::exit(1);
    }
    return fd;
}

void put32(uint8_t* p, uint32_t v) {
    for (int i = 0; i < 4; ++i) p[i] = static_cast<uint8_t>(v >> (8 * i));
}
void put16(uint8_t* p, uint16_t v) {
    p[0] = static_cast<uint8_t>(v);
    p[1] = static_cast<uint8_t>(v >> 8);
}

ssize_t send_frame(int fd, uint32_t magic, uint16_t version, uint16_t type,
                   uint32_t request_id, const uint8_t* body, size_t len) {
    uint8_t frame[MOZART_CTL_HEADER_BYTES + MOZART_CTL_MAX_BODY_BYTES];
    put32(frame, magic);
    put16(frame + 4, version);
    put16(frame + 6, type);
    put32(frame + 8, request_id);
    put32(frame + 12, static_cast<uint32_t>(len));
    std::memcpy(frame + MOZART_CTL_HEADER_BYTES, body, len);
    return ::send(fd, frame, MOZART_CTL_HEADER_BYTES + len, MSG_NOSIGNAL);
}

// 接收一帧；返回 n<=0 表示对端关闭，-2 表示超时。
ssize_t recv_frame(int fd, uint8_t* buffer, size_t cap, int timeout_ms) {
    pollfd pfd{fd, POLLIN, 0};
    if (::poll(&pfd, 1, timeout_ms) <= 0) return -2;
    return ::recv(fd, buffer, cap, 0);
}

struct ReplyHeader {
    uint16_t version = 0;
    uint16_t type = 0;
    uint32_t request_id = 0;
    std::vector<uint8_t> body;
};

ReplyHeader parse_frame(const uint8_t* buffer, ssize_t n) {
    ReplyHeader out;
    out.version = static_cast<uint16_t>(buffer[4] | (buffer[5] << 8));
    out.type = static_cast<uint16_t>(buffer[6] | (buffer[7] << 8));
    out.request_id = static_cast<uint32_t>(buffer[8])
        | (static_cast<uint32_t>(buffer[9]) << 8)
        | (static_cast<uint32_t>(buffer[10]) << 16)
        | (static_cast<uint32_t>(buffer[11]) << 24);
    out.body.assign(buffer + MOZART_CTL_HEADER_BYTES, buffer + n);
    return out;
}

struct StubLoadedEngine final : IEngine {
    explicit StubLoadedEngine(std::function<void()> on_destroy = {})
        : on_destroy_(std::move(on_destroy)) {}
    ~StubLoadedEngine() override {
        if (on_destroy_) on_destroy_();
    }
    bool load(const std::filesystem::path&) override { return true; }
    bool loaded() const override { return true; }
    std::optional<OnnxInput::Type> input_type(const std::string&) const override {
        return OnnxInput::Type::Float;
    }
    std::vector<float> run(
        const std::vector<const char*>&,
        const std::vector<std::vector<int64_t>>&,
        const std::vector<std::vector<float>>&,
        const std::vector<const char*>&) override {
        return {};
    }
    std::vector<float> run(const std::vector<OnnxInput>&,
                           const std::vector<const char*>&) override {
        return {};
    }
    void unload() override {}

private:
    std::function<void()> on_destroy_;
};

void create_fake_model_assets(const std::filesystem::path& model_dir,
                              const std::string& model_id) {
    std::filesystem::create_directories(model_dir);
    { std::ofstream(model_dir / "config.json") << "{}"; }
    { std::ofstream(model_dir / (model_id + ".onnx")); }
}

} // namespace

int main() {
    auto make_session = [] {
        auto backend = std::make_unique<FakeBackend>();
        FakeBackend* raw = backend.get();
        return std::pair{std::make_unique<StreamSession>(std::move(backend)), raw};
    };

    std::printf("test_hello_and_body_validation\n");
    {
        auto [session, backend] = make_session();
        Reply reply = parse_reply(session->handle(
            make_message(MOZART_CTL_RVC_HELLO, nlohmann::json::object())));
        CHECK(reply.status == "ok" && reply.data.at("version") == kRvcVersion,
              "hello reports the service version");
        reply = parse_reply(session->handle(make_message(MOZART_CTL_RVC_HELLO,
                                                          nlohmann::json::object())));
        CHECK(reply.status == "ok", "hello accepts an empty body");
        CtlMessage bad_body;
        bad_body.type = MOZART_CTL_RVC_HELLO;
        bad_body.body = {'}', '{'};
        reply = parse_reply(session->handle(bad_body));
        CHECK(reply.code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "malformed body is rejected once at the entry");
    }

    std::printf("test_load_model_three_way_result\n");
    {
        auto [session, backend] = make_session();
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", 42}})))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "non-string model_id is rejected");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", ""}})))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "empty model_id is rejected");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "missing"}})))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "missing model maps to InvalidArgument");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "broken"}})))
                  .code == MOZART_CTL_CODE_INFERENCE_FAILED,
              "engine failure maps to InferenceFailed");
        const Reply ok = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        CHECK(ok.status == "ok" && ok.data.at("model_id") == "qiqi"
              && ok.data.at("model_version") == "v9"
              && ok.data.at("model_handle") == 1,
              "successful load returns identity and handle");
        CHECK(ok.data.at("capabilities") ==
                  nlohmann::json({"realtime", "file"}),
              "capabilities report realtime and file");
    }

    std::printf("test_start_stream_validation_and_busy\n");
    {
        auto [session, backend] = make_session();
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, start_body(1))))
                  .code == MOZART_CTL_CODE_NOT_LOADED,
              "start before load is NotLoaded");
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));

        nlohmann::json body = start_body(1);
        body["kind"] = "bogus";
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, body)))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "unknown kind is rejected");
        body = start_body(99);
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, body)))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "stale model_handle is rejected");
        body = start_body(1);
        body["pitch_shift"] = 13;
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, body)))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "out-of-range parameter is rejected");
        body = start_body(1);
        body.erase("protect");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, body)))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "missing field is rejected");
        body = start_body(1);
        body["f0_method"] = "harvest";
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, body)))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "unsupported f0_method is rejected");

        backend->allow_realtime = false;
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, start_body(1))))
                  .code == MOZART_CTL_CODE_UNSUPPORTED,
              "missing realtime assets refuse realtime (no silent downgrade)");
        backend->allow_realtime = true;

        const Reply ok = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_START_STREAM, start_body(1))));
        CHECK(ok.status == "ok" && ok.data.at("stream_kind") == "realtime",
              "valid start returns the stream kind");
        CHECK(backend->last_realtime
              && backend->last_params.pitch_shift == 0
              && backend->last_params.f0_method == "rmvpe",
              "backend receives the fixed session parameters");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, start_body(1))))
                  .code == MOZART_CTL_CODE_BUSY,
              "second start while active is Busy");
    }

    std::printf("test_realtime_knob_parsing_and_validation\n");
    {
        auto [session, backend] = make_session();
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        auto start = [&](const nlohmann::json& body) {
            return parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_START_STREAM, body)));
        };
        auto stop = [&] {
            parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));
        };

        // 缺省携带：四个旋钮取 realtime_geometry.hpp 的规范默认值。
        Reply ok = start(start_body(1));
        CHECK(ok.status == "ok", "realtime start without knobs is accepted");
        CHECK(backend->last_realtime_options.crossfade_ms == kRealtimeDefaultCrossfadeMs
              && backend->last_realtime_options.sola_search_ms == kRealtimeDefaultSolaSearchMs
              && backend->last_realtime_options.startup_delay_ms == kRealtimeDefaultStartupDelayMs
              && backend->last_realtime_options.skip_silence == kRealtimeDefaultSkipSilence,
              "backend receives the four canonical knob defaults");
        stop();

        // 显式合法值原样透传：overlap 锁为 50 + 10 = 60 ms，startup 与 skip 可调。
        nlohmann::json body = start_body(1);
        body["crossfade_ms"] = kRealtimeMaxCrossfadeMs;
        body["sola_search_ms"] = kRealtimeMaxSolaSearchMs;
        body["startup_delay_ms"] = 200;
        body["skip_silence"] = false;
        ok = start(body);
        CHECK(ok.status == "ok"
              && backend->last_realtime_options.crossfade_ms == kRealtimeMaxCrossfadeMs
              && backend->last_realtime_options.sola_search_ms == kRealtimeMaxSolaSearchMs
              && backend->last_realtime_options.startup_delay_ms == 200
              && backend->last_realtime_options.skip_silence == false,
              "explicit knobs reach the backend unchanged");
        stop();

        // 上限边界合法：50 + 10 = 60 ms、15000 ms 均为网格倍数。
        body = start_body(1);
        body["crossfade_ms"] = kRealtimeMaxCrossfadeMs;
        body["sola_search_ms"] = kRealtimeMaxSolaSearchMs;
        body["startup_delay_ms"] = kRealtimeMaxStartupDelayMs;
        ok = start(body);
        CHECK(ok.status == "ok"
              && backend->last_realtime_options.crossfade_ms == kRealtimeMaxCrossfadeMs
              && backend->last_realtime_options.startup_delay_ms == kRealtimeMaxStartupDelayMs,
              "upper bounds are accepted when they stay on the grid");
        stop();

        // overlap 锁定只针对块几何：startup_delay_ms 在合法范围内变动仍被接受。
        for (uint32_t delay : {0u, 20u, 200u, 400u, kRealtimeMaxStartupDelayMs}) {
            body = start_body(1);
            body["startup_delay_ms"] = delay;
            ok = start(body);
            CHECK(ok.status == "ok"
                  && backend->last_realtime_options.startup_delay_ms == delay,
                  "startup_delay_ms stays adjustable while overlap is locked");
            stop();
        }

        auto rejected = [&](const nlohmann::json& bad, const char* msg) {
            const Reply reply = start(bad);
            CHECK(reply.code == MOZART_CTL_CODE_INVALID_ARGUMENT, msg);
        };
        body = start_body(1);
        body["crossfade_ms"] = kRealtimeMaxCrossfadeMs + 1;
        rejected(body, "crossfade above the bound is rejected");
        body = start_body(1);
        body["sola_search_ms"] = kRealtimeMaxSolaSearchMs + 1;
        rejected(body, "sola above the bound is rejected");
        body = start_body(1);
        body["startup_delay_ms"] = kRealtimeMaxStartupDelayMs + 1;
        rejected(body, "startup above the bound is rejected");
        // overlap 小于引擎形状对应的定值：分析窗帧数与资产不符，入口拒绝。
        // 原因必须说明是定值而非范围（与 core/src/config.rs 同口径）。
        const uint32_t locked[][2] = {{40, 10}, {30, 10}, {40, 5}, {0, 0}, {50, 0}};
        for (const auto& pair : locked) {
            body = start_body(1);
            body["crossfade_ms"] = pair[0];
            body["sola_search_ms"] = pair[1];
            const Reply reply = start(body);
            const std::string label =
                std::to_string(pair[0]) + "+" + std::to_string(pair[1]);
            CHECK(reply.code == MOZART_CTL_CODE_INVALID_ARGUMENT
                  && reply.reason.find("must equal") != std::string::npos
                  && reply.reason.find("fixed at the maximum overlap") != std::string::npos
                  && reply.reason.find("not implemented") != std::string::npos,
                  (label + " below the locked overlap is rejected with a reason").c_str());
        }
        // 启动缓冲违反契约帧整除：入口拒绝，不冒到推理层。
        body = start_body(1);
        body["startup_delay_ms"] = 410;
        Reply off_grid = start(body);
        CHECK(off_grid.code == MOZART_CTL_CODE_INVALID_ARGUMENT
              && off_grid.reason.find("multiple of") != std::string::npos,
              "startup 410 off the contract frame grid is rejected with a reason");
        // 类型与位宽：非无符号整数、超 u32（不得窄化回绕成合法值）。
        body = start_body(1);
        body["crossfade_ms"] = "30";
        rejected(body, "string crossfade is rejected");
        body = start_body(1);
        body["sola_search_ms"] = -1;
        rejected(body, "negative sola is rejected");
        body = start_body(1);
        body["startup_delay_ms"] = 200.5;
        rejected(body, "fractional startup is rejected");
        body = start_body(1);
        body["skip_silence"] = "true";
        rejected(body, "string skip_silence is rejected");
        body = start_body(1);
        body["crossfade_ms"] = 4'294'967'296ull + 30;   // 窄化后等于 30
        rejected(body, "crossfade beyond u32 is rejected, not wrapped");

        // 拒绝不得留下活动流：下一次合法 start 仍是 ok，而不是 Busy。
        CHECK(start(start_body(1)).status == "ok",
              "rejected knobs leave no active stream");
        stop();

        // kind=file 不读 realtime 旋钮：即使值非法也不校验。
        body = start_body(1);
        body["kind"] = "file";
        body["total_frames"] = 10;
        body["crossfade_ms"] = "bogus";
        body["startup_delay_ms"] = 410;
        CHECK(start(body).status == "ok", "file kind ignores realtime knobs");
    }

    std::printf("test_file_kind_capability_gate\n");
    {
        auto [session, backend] = make_session();
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        backend->allow_file = false;
        nlohmann::json body = start_body(1);
        body["kind"] = "file";
        body["total_frames"] = 10;
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, body)))
                  .code == MOZART_CTL_CODE_UNSUPPORTED,
              "missing offline generator refuses file kind");
    }

    std::printf("test_list_models\n");
    {
        auto [session, backend] = make_session();
        Reply reply = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LIST_MODELS, nlohmann::json::object())));
        CHECK(reply.status == "ok", "list models answers ok");
        nlohmann::json models = reply.data.at("models");
        CHECK(models.size() == 2 && models[0].at("id") == "alpha"
              && models[0].at("exists") == true
              && models[1].at("id") == "beta"
              && models[1].at("exists") == false,
              "listing carries id and exists per entry");
        CHECK(models[0].at("loaded") == false && models[1].at("loaded") == false,
              "nothing is loaded before LoadModel");

        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "alpha"}})));
        reply = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LIST_MODELS, nlohmann::json::object())));
        models = reply.data.at("models");
        CHECK(models[0].at("loaded") == true && models[1].at("loaded") == false,
              "loaded follows the current model id");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object())))
                  .data.at("state") == "loaded",
              "list models is read-only and does not start a stream");
    }

    std::printf("test_list_models_directory_scan\n");
    {
        // 真实 ModelManager 目录扫描（InferenceBackend，无 GPU 不加载）：
        // alpha 资产齐全、beta 空目录、散文件不计入清单。
        const auto dir = std::filesystem::temp_directory_path()
            / ("mozart-rvc-models-" + std::to_string(::getpid()));
        std::filesystem::remove_all(dir);
        std::filesystem::create_directories(dir / "alpha");
        std::filesystem::create_directories(dir / "beta");
        { std::ofstream(dir / "alpha" / "config.json") << "{}"; }
        { std::ofstream(dir / "alpha" / "alpha.onnx"); }
        { std::ofstream(dir / "stray.txt"); }

        InferenceBackendConfig config;
        config.models_dir = dir;
        StreamSession session(std::make_unique<InferenceBackend>(config));
        const Reply reply = parse_reply(session.handle(make_message(
            MOZART_CTL_RVC_LIST_MODELS, nlohmann::json::object())));
        CHECK(reply.status == "ok", "directory scan answers ok");
        const nlohmann::json models = reply.data.at("models");
        CHECK(models.size() == 2, "only model directories are listed");
        CHECK(models[0].at("id") == "alpha" && models[0].at("exists") == true
              && models[0].at("loaded") == false,
              "complete assets report exists and unloaded");
        CHECK(models[1].at("id") == "beta" && models[1].at("exists") == false,
              "empty directory reports missing assets");
        std::filesystem::remove_all(dir);
    }

    std::printf("test_load_model_registry_resolution\n");
    {
        // 注册表 path 在 models_dir 之外且 models_dir 未配置：入口不预检目录，
        // 加载交给 ModelManager。无 ORT 主机停在引擎加载，reason 必须是
        // ModelManager 路径的失败口径，而非入口预检的拒绝口径。
        const auto dir = std::filesystem::temp_directory_path()
            / ("mozart-rvc-registry-" + std::to_string(::getpid()));
        std::filesystem::remove_all(dir);
        std::filesystem::create_directories(dir / "qiqi");
        { std::ofstream(dir / "qiqi" / "config.json") << "{}"; }
        { std::ofstream(dir / "qiqi" / "qiqi.onnx"); }

        InferenceBackendConfig config;
        config.models = {{"qiqi", "rvc", dir / "qiqi"}};
        StreamSession session(std::make_unique<InferenceBackend>(config));
        const Reply reply = parse_reply(session.handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        CHECK(reply.code == MOZART_CTL_CODE_INFERENCE_FAILED
              && reply.reason.rfind("model load failed", 0) == 0,
              "registry path reaches ModelManager without models_dir precheck");

        // 注册表与 models_dir 皆空：模型不存在，归 NotFound（请求错误），
        // 与引擎加载失败区分，不静默成功。
        StreamSession empty(std::make_unique<InferenceBackend>(
            InferenceBackendConfig{}));
        const Reply none = parse_reply(empty.handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        CHECK(none.code == MOZART_CTL_CODE_INVALID_ARGUMENT
              && none.reason.rfind("model not found", 0) == 0,
              "unknown model maps to NotFound/InvalidArgument");
        std::filesystem::remove_all(dir);
    }

    std::printf("test_file_start_validation\n");
    {
        auto [session, backend] = make_session();
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        auto file_body = [](uint64_t handle) {
            nlohmann::json body = start_body(handle);
            body["kind"] = "file";
            body["total_frames"] = 10;
            return body;
        };
        auto rejected = [&](const nlohmann::json& body, const char* msg) {
            CHECK(parse_reply(session->handle(make_message(
                      MOZART_CTL_RVC_START_STREAM, body)))
                      .code == MOZART_CTL_CODE_INVALID_ARGUMENT, msg);
        };
        nlohmann::json body = file_body(1);
        body.erase("total_frames");
        rejected(body, "file without total_frames is rejected");
        body = file_body(1);
        body["total_frames"] = 0;
        rejected(body, "zero total_frames is rejected");
        body = file_body(1);
        body["total_frames"] = -3;
        rejected(body, "negative total_frames is rejected");
        body = file_body(1);
        body["total_frames"] = 1.5;
        rejected(body, "fractional total_frames is rejected");
        body = file_body(1);
        body["total_frames"] = "10";
        rejected(body, "string total_frames is rejected");
        body = file_body(1);
        body["total_frames"] = 4'294'967'296ull;   // u32 契约上限之外
        rejected(body, "total_frames beyond u32 is rejected");

        body = file_body(1);
        const Reply ok = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_START_STREAM, body)));
        CHECK(ok.status == "ok" && ok.data.at("stream_kind") == "file",
              "valid file start returns the stream kind");
        CHECK(!backend->last_realtime
              && backend->last_file_options.total_frames == 10,
              "backend receives total_frames");
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));

        // realtime 忽略 file 字段：即使值非法也不校验。
        body = start_body(1);
        body["total_frames"] = "bogus";
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, body))).status == "ok",
              "realtime ignores total_frames");
    }

    std::printf("test_get_status_snapshot\n");
    {
        auto [session, backend] = make_session();
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_START_STREAM, start_body(1))));

        Reply reply = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object())));
        const nlohmann::json& status = reply.data;
        CHECK(reply.status == "ok", "get status answers ok");
        CHECK(status.at("state") == "streaming", "state is streaming");
        CHECK(status.at("model_id") == "qiqi"
              && status.at("model_version") == "v9"
              && status.at("stream_kind") == "realtime",
              "model and stream fields are populated");
        CHECK(status.at("frames_in") == 10 && status.at("frames_out") == 9
              && status.at("frames_dropped") == 1 && status.at("blocks") == 2
              && status.at("queue_depth") == 3,
              "counter fields come from the worker snapshot");
        CHECK(status.at("capabilities") == nlohmann::json({"realtime", "file"}),
              "capabilities field is present");
        CHECK(status.contains("inference_ms_last")
              && status.at("inference_ms_last").is_number(),
              "timing fields present when measured");

        // 停流后：状态回到 loaded，计数保留最终快照。
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));
        CHECK(backend->stop_calls.load() >= 1,
              "stop reaches the worker");
        reply = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object())));
        CHECK(reply.data.at("state") == "loaded", "state is loaded after stop");
        CHECK(reply.data.at("stream_kind").is_null(),
              "stream_kind is null after stop");
        CHECK(reply.data.at("frames_out") == 9,
              "final counters stay queryable after stop");
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())))
                  .status == "ok",
              "stop is idempotent");
    }

    std::printf("test_reset_and_unknown_command\n");
    {
        auto [session, backend] = make_session();
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_START_STREAM, start_body(1))));
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_RESET_STREAM, nlohmann::json::object())));
        CHECK(backend->reset_calls.load() == 1,
              "reset reaches the active stream");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_DAEMON_HELLO, nlohmann::json::object())))
                  .code == MOZART_CTL_CODE_UNKNOWN_COMMAND,
              "unknown command type is rejected");
    }

    std::printf("test_set_params_validation_and_state_gates\n");
    {
        auto [session, backend] = make_session();
        auto params_body = [] {
            return nlohmann::json{
                {"pitch_shift", 4},
                {"index_rate", 0.5},
                {"rms_mix_rate", 0.8},
                {"protect", 0.25},
                {"f0_method", "rmvpe"},
            };
        };

        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_SET_PARAMS, params_body())))
                  .code == MOZART_CTL_CODE_NOT_LOADED,
              "set_params before load is NotLoaded");

        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_SET_PARAMS, params_body())))
                  .code == MOZART_CTL_CODE_NOT_READY,
              "set_params without an active stream is NotReady");

        nlohmann::json file_start = start_body(1);
        file_start["kind"] = "file";
        file_start["total_frames"] = 10;
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_START_STREAM, file_start)));
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_SET_PARAMS, params_body())))
                  .code == MOZART_CTL_CODE_BUSY,
              "set_params during a file stream is Busy");
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));

        auto malformed_start = start_body(1);
        malformed_start["manual_params"] = "false";
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, malformed_start)))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "non-boolean manual_params in StartStream is rejected");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, start_body(1)))).status == "ok"
              && !backend->last_params.manual_params,
              "omitted manual_params in StartStream defaults to automatic");
        const int stops_before = backend->stop_calls.load();

        auto bad_set = [&](const nlohmann::json& bad, const char* msg) {
            CHECK(parse_reply(session->handle(make_message(
                      MOZART_CTL_RVC_SET_PARAMS, bad)))
                      .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
                  msg);
        };
        nlohmann::json bad = params_body();
        bad.erase("protect");
        bad_set(bad, "missing parameter in set_params is rejected");
        bad = params_body();
        bad["pitch_shift"] = 13;
        bad_set(bad, "out-of-range pitch_shift in set_params is rejected");
        bad = params_body();
        bad["pitch_shift"] = 4'294'967'296ll;
        bad_set(bad, "overflowing pitch_shift in set_params is rejected");
        bad = params_body();
        bad["f0_method"] = "harvest";
        bad_set(bad, "unsupported f0_method in set_params is rejected");
        bad = params_body();
        bad["skip_silence"] = "false";
        bad_set(bad, "non-boolean skip_silence in set_params is rejected");
        bad = params_body();
        bad["manual_params"] = 1;
        bad_set(bad, "non-boolean manual_params in set_params is rejected");
        CHECK(backend->set_params_calls.load() == 0
              && backend->last_params.pitch_shift == 0,
              "rejected set_params does not mutate backend parameters");

        Reply ok = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_SET_PARAMS, params_body())));
        CHECK(ok.status == "ok", "valid set_params succeeds during realtime stream");
        CHECK(backend->set_params_calls.load() == 1
              && backend->last_params.pitch_shift == 4
              && std::fabs(backend->last_params.index_rate - 0.5) < 1e-6
              && std::fabs(backend->last_params.rms_mix_rate - 0.8) < 1e-6
              && std::fabs(backend->last_params.protect - 0.25) < 1e-6
              && !backend->last_params.manual_params
              && backend->skip_silence_calls.load() == 0
              && backend->stop_calls.load() == stops_before,
              "set_params updates session parameters without stopping stream");

        nlohmann::json with_skip = params_body();
        with_skip["pitch_shift"] = -3;
        with_skip["skip_silence"] = false;
        with_skip["manual_params"] = true;
        ok = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_SET_PARAMS, with_skip)));
        CHECK(ok.status == "ok"
              && backend->set_params_calls.load() == 2
              && backend->last_params.pitch_shift == -3
              && backend->skip_silence_calls.load() == 1
              && !backend->last_skip_silence
              && backend->last_params.manual_params
              && backend->stop_calls.load() == stops_before,
              "set_params updates both optional switches without stopping stream");
        const auto active_mode = [&] {
            return parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object()))).data.at("manual_params");
        };
        CHECK(active_mode() == true, "GetStatus reports the worker's accepted mode");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_SET_PARAMS, params_body()))).status == "ok"
              && !backend->last_params.manual_params
              && backend->stop_calls.load() == stops_before,
              "omitted manual_params takes the default even after enabling it");
        CHECK(active_mode() == false, "GetStatus reflects the latest SetParams request");

        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));
        CHECK(active_mode().is_null(), "GetStatus has no mode when the stream has stopped");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_SET_PARAMS, params_body())))
                  .code == MOZART_CTL_CODE_NOT_READY,
              "set_params after stop is NotReady");
    }

    std::printf("test_inferencer_and_pipeline_set_parameters\n");
    {
        const auto dir = std::filesystem::temp_directory_path()
            / ("mozart-rvc-params-unit-" + std::to_string(::getpid()));
        std::filesystem::remove_all(dir);
        std::filesystem::create_directories(dir);

        // 1. 直接测 RVCInferencer::set_parameters() + snapshot_params()（无 GPU 构造）。
        auto model = std::make_shared<RVCModel>("dummy", dir);
        auto extractor = std::make_shared<FeatureExtractor>(
            std::filesystem::path{}, std::nullopt, "cpu", false,
            /*mock_hubert=*/true, /*mock_rmvpe=*/true,
            std::nullopt, std::nullopt, /*defer_quality=*/true);
        RVCInferencer inferencer(
            model, extractor, 16000, 48000, "rmvpe", 2, 0.4f, 0.8f, 0.25f, 1);

        auto snap = inferencer.snapshot_params();
        CHECK(snap.f0_method == "rmvpe" && snap.pitch_shift == 2
              && std::fabs(snap.index_rate - 0.4f) < 1e-6f
              && std::fabs(snap.rms_mix_rate - 0.8f) < 1e-6f
              && std::fabs(snap.protect - 0.25f) < 1e-6f
              && snap.index_nprobe == 1,
              "inferencer snapshot starts with initial parameters");

        inferencer.set_parameters("rmvpe", -5, 0.75f, 0.6f, 0.15f, 2);
        snap = inferencer.snapshot_params();
        CHECK(snap.f0_method == "rmvpe" && snap.pitch_shift == -5
              && std::fabs(snap.index_rate - 0.75f) < 1e-6f
              && std::fabs(snap.rms_mix_rate - 0.6f) < 1e-6f
              && std::fabs(snap.protect - 0.15f) < 1e-6f
              && snap.index_nprobe == 2,
              "inferencer set_parameters updates snapshot in-place");

        // 多线程并发读写不得出现撕裂快照。
        std::atomic<bool> stop_race{false};
        std::atomic<bool> torn{false};
        std::thread writer([&] {
            for (int i = 0; i < 2000; ++i) {
                if ((i & 1) == 0) {
                    inferencer.set_parameters("rmvpe", 3, 0.2f, 0.4f, 0.1f, 1);
                } else {
                    inferencer.set_parameters("rmvpe", -4, 0.9f, 0.7f, 0.45f, 3);
                }
            }
            stop_race.store(true, std::memory_order_release);
        });
        std::thread reader([&] {
            while (!stop_race.load(std::memory_order_acquire)) {
                const auto s = inferencer.snapshot_params();
                const bool is_a = s.pitch_shift == 3
                    && std::fabs(s.index_rate - 0.2f) < 1e-6f
                    && std::fabs(s.rms_mix_rate - 0.4f) < 1e-6f
                    && std::fabs(s.protect - 0.1f) < 1e-6f
                    && s.index_nprobe == 1;
                const bool is_b = s.pitch_shift == -4
                    && std::fabs(s.index_rate - 0.9f) < 1e-6f
                    && std::fabs(s.rms_mix_rate - 0.7f) < 1e-6f
                    && std::fabs(s.protect - 0.45f) < 1e-6f
                    && s.index_nprobe == 3;
                const bool is_init = s.pitch_shift == -5
                    && std::fabs(s.index_rate - 0.75f) < 1e-6f;
                if (!is_a && !is_b && !is_init) {
                    torn.store(true, std::memory_order_relaxed);
                }
            }
        });
        writer.join();
        reader.join();
        CHECK(!torn.load(), "concurrent set_parameters and snapshot_params never tear");

        // 2. RealRVCPipeline::set_parameters 未加载模型时不崩溃且更新持久 parameters_。
        auto manager = std::make_shared<ModelManager>(dir, "cpu", false, 1);
        RealRVCPipeline pipeline(
            manager, dir / "missing_hubert.onnx", std::nullopt, 16000, 48000,
            "cpu", false, RvcMockConfig{true, true, true}, RvcParameters{},
            dir / "missing_rt_hubert.onnx", dir / "missing_rt_rmvpe.onnx");
        RvcParameters updated;
        updated.pitch_shift = 6;
        updated.index_rate = 0.55;
        updated.rms_mix_rate = 0.7;
        updated.protect = 0.2;
        CHECK(pipeline.set_parameters(updated), "pipeline set_parameters returns ok");
        CHECK(pipeline.parameters().pitch_shift == 6
              && std::fabs(pipeline.parameters().index_rate - 0.55) < 1e-6
              && std::fabs(pipeline.parameters().rms_mix_rate - 0.7) < 1e-6
              && std::fabs(pipeline.parameters().protect - 0.2) < 1e-6
              && pipeline.current_model_id().empty(),
              "pipeline set_parameters updates stored parameters without loaded model");

        std::filesystem::remove_all(dir);
    }

    std::printf("test_reload_registry_validation_and_active_stream\n");
    {
        auto [session, backend] = make_session();
        const auto list_ids = [&] {
            std::vector<std::string> ids;
            const Reply r = parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_LIST_MODELS, nlohmann::json::object())));
            for (const auto& entry : r.data.at("models")) {
                ids.push_back(entry.at("id").get<std::string>());
            }
            return ids;
        };
        const auto original_ids = list_ids();

        const auto reject = [&](const nlohmann::json& bad_body, const char* msg) {
            const Reply r = parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_RELOAD_REGISTRY, bad_body)));
            CHECK(r.code == MOZART_CTL_CODE_INVALID_ARGUMENT
                  && backend->reload_calls.load() == 0
                  && list_ids() == original_ids,
                  msg);
        };

        reject(nlohmann::json::object(), "missing models field is rejected");
        reject({{"models", nlohmann::json::array()}, {"extra", true}},
               "unknown top-level field is rejected");
        reject({{"models", "alpha"}}, "non-array models string is rejected");
        reject({{"models", nlohmann::json::object()}}, "non-array models object is rejected");
        reject({{"models", nullptr}}, "null models is rejected");
        reject({{"models", {"alpha"}}}, "non-object model entry is rejected");
        reject({{"models", {{{"path", "/tmp/a"}}}}}, "entry missing id is rejected");
        reject({{"models", {{{"id", "a"}}}}}, "entry missing path is rejected");
        reject({{"models", {{{"id", 1}, {"path", "/tmp/a"}}}}}, "non-string id is rejected");
        reject({{"models", {{{"id", "a"}, {"path", 1}}}}}, "non-string path is rejected");
        reject({{"models", {{{"id", ""}, {"path", "/tmp/a"}}}}}, "empty id is rejected");
        reject({{"models", {{{"id", "a"}, {"path", ""}}}}}, "empty path is rejected");
        reject({{"models", {{{"id", "a"}, {"path", std::string("/tmp/a\0b", 8)}}}}},
               "path with NUL control character is rejected");
        reject({{"models", {{{"id", "a"}, {"path", "/tmp/a\nb"}}}}},
               "path with newline control character is rejected");
        reject({{"models", {{{"id", "a"}, {"path", "/tmp/a\rb"}}}}},
               "path with carriage return control character is rejected");
        reject({{"models", {{{"id", "a/b"}, {"path", "/tmp/a"}}}}}, "id with slash is rejected");
        reject({{"models", {{{"id", "a\\b"}, {"path", "/tmp/a"}}}}}, "id with backslash is rejected");
        reject({{"models", {{{"id", ".."}, {"path", "/tmp/a"}}}}}, "dot-dot id is rejected");
        reject({{"models", {{{"id", "a..b"}, {"path", "/tmp/a"}}}}}, "id containing '..' is rejected");
        reject({{"models", {{{"id", "."}, {"path", "/tmp/a"}}}}}, "single-dot id is rejected");
        reject({{"models", {{{"id", "a\nb"}, {"path", "/tmp/a"}}}}}, "id with newline is rejected");
        reject({{"models", {{{"id", std::string("a\0b", 3)}, {"path", "/tmp/a"}}}}},
               "id with NUL control character is rejected");
        reject({{"models", {{{"id", "a"}, {"path", "/tmp/1"}},
                            {{"id", "a"}, {"path", "/tmp/2"}}}}},
               "duplicate id is rejected");
        reject({{"models", {{{"id", "a"}, {"path", "/tmp/a"}, {"type", "rvc"}}}}},
               "unknown entry field is rejected");

        // 启动活动实时流后执行热重载：流必须不被中断，状态保持 streaming。
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "alpha"}})));
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, start_body(1)))).status == "ok",
              "realtime stream starts before registry reload");
        const int stops_before = backend->stop_calls.load();

        const Reply reload_ok = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_RELOAD_REGISTRY,
            {{"models", {
                {{"id", "Frieren_v2.40k"}, {"path", "/models/frieren"}},
                {{"id", "delta"}, {"path", "/models/delta"}},
            }}})));
        CHECK(reload_ok.status == "ok" && reload_ok.data.at("count") == 2,
              "valid reload during active stream succeeds and returns count");
        CHECK(backend->reload_calls.load() == 1
              && backend->last_reloaded.size() == 2
              && backend->last_reloaded[0].type == "rvc",
              "backend receives normalized rvc ModelEntry list");
        CHECK(backend->stop_calls.load() == stops_before,
              "reload_registry does not stop or interrupt active stream");

        const Reply status = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object())));
        CHECK(status.data.at("state") == "streaming"
              && status.data.at("model_id") == "alpha"
              && status.data.at("stream_kind") == "realtime",
              "active stream stays streaming with original loaded model after reload");
        CHECK(list_ids() == std::vector<std::string>({"Frieren_v2.40k", "delta"}),
              "ListModels immediately reflects reloaded registry");

        // 活动流在热重载后仍可正常在线调参。
        const Reply set_ok = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_SET_PARAMS,
            {{"pitch_shift", 2}, {"index_rate", 0.3}, {"rms_mix_rate", 0.9},
             {"protect", 0.33}, {"f0_method", "rmvpe"}})));
        CHECK(set_ok.status == "ok" && backend->stop_calls.load() == stops_before,
              "active stream continues accepting SetParams after reload");

        // 允许重载为空注册表（count == 0）。
        const Reply empty_ok = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_RELOAD_REGISTRY, {{"models", nlohmann::json::array()}})));
        CHECK(empty_ok.status == "ok" && empty_ok.data.at("count") == 0,
              "empty models array reload succeeds with count 0");
    }

    std::printf("test_reload_registry_inference_backend\n");
    {
        const auto dir = std::filesystem::temp_directory_path()
            / ("mozart-rvc-reload-backend-" + std::to_string(::getpid()));
        std::filesystem::remove_all(dir);
        create_fake_model_assets(dir / "models" / "alpha", "alpha");
        create_fake_model_assets(dir / "models" / "beta", "beta");
        std::filesystem::create_directories(dir / "models" / "gamma_empty");
        create_fake_model_assets(dir / "ext" / "gamma_ready", "gamma");

        InferenceBackendConfig config;
        config.models_dir = dir / "models";
        config.models = {{"alpha", "rvc", dir / "models" / "alpha"}};
        StreamSession session(std::make_unique<InferenceBackend>(config));

        // 1. 热新增 beta（资产齐全）与 gamma（空目录）。
        Reply reply = parse_reply(session.handle(make_message(
            MOZART_CTL_RVC_RELOAD_REGISTRY,
            {{"models", {
                {{"id", "alpha"}, {"path", (dir / "models" / "alpha").string()}},
                {{"id", "beta"}, {"path", (dir / "models" / "beta").string()}},
                {{"id", "gamma"}, {"path", (dir / "models" / "gamma_empty").string()}},
            }}})));
        CHECK(reply.status == "ok" && reply.data.at("count") == 3,
              "InferenceBackend reload adds new models");

        Reply list = parse_reply(session.handle(make_message(
            MOZART_CTL_RVC_LIST_MODELS, nlohmann::json::object())));
        CHECK(list.data.at("models").size() == 3
              && list.data.at("models")[0].at("id") == "alpha"
              && list.data.at("models")[0].at("exists") == true
              && list.data.at("models")[1].at("id") == "beta"
              && list.data.at("models")[1].at("exists") == true
              && list.data.at("models")[2].at("id") == "gamma"
              && list.data.at("models")[2].at("exists") == false,
              "ListModels immediately reflects disk assets after hot add");

        // 2. 路径变更热重载：gamma 切换到带资产的新路径后 exists 立即变 true。
        reply = parse_reply(session.handle(make_message(
            MOZART_CTL_RVC_RELOAD_REGISTRY,
            {{"models", {
                {{"id", "alpha"}, {"path", (dir / "models" / "alpha").string()}},
                {{"id", "gamma"}, {"path", (dir / "ext" / "gamma_ready").string()}},
            }}})));
        CHECK(reply.status == "ok" && reply.data.at("count") == 2,
              "InferenceBackend reload removes beta and repoints gamma");

        list = parse_reply(session.handle(make_message(
            MOZART_CTL_RVC_LIST_MODELS, nlohmann::json::object())));
        CHECK(list.data.at("models").size() == 2
              && list.data.at("models")[0].at("id") == "alpha"
              && list.data.at("models")[1].at("id") == "gamma"
              && list.data.at("models")[1].at("exists") == true,
              "ListModels drops removed beta and updates gamma exists for new path");

        // 3. 非空注册表下，即使 beta 目录仍在 models_dir，LoadModel 必须返回 NotFound/InvalidArgument。
        const Reply removed_load = parse_reply(session.handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "beta"}})));
        CHECK(removed_load.code == MOZART_CTL_CODE_INVALID_ARGUMENT
              && removed_load.reason.rfind("model not found", 0) == 0,
              "removed model does not fall back to models_dir when registry is non-empty");

        std::filesystem::remove_all(dir);
    }

    std::printf("test_model_manager_reload_registry_cache_and_protection\n");
    {
        const auto dir = std::filesystem::temp_directory_path()
            / ("mozart-rvc-mm-reload-" + std::to_string(::getpid()));
        std::filesystem::remove_all(dir);
        create_fake_model_assets(dir / "models" / "active", "active");
        create_fake_model_assets(dir / "v2" / "active", "active");
        create_fake_model_assets(dir / "models" / "pinned", "pinned");
        create_fake_model_assets(dir / "models" / "idle", "idle");
        create_fake_model_assets(dir / "v1" / "moved", "moved");
        create_fake_model_assets(dir / "v2" / "moved", "moved");
        create_fake_model_assets(dir / "v1" / "rebound", "rebound");
        create_fake_model_assets(dir / "v2" / "rebound", "rebound");
        create_fake_model_assets(dir / "v3" / "rebound", "rebound");
        create_fake_model_assets(dir / "ext" / "fresh", "fresh");
        create_fake_model_assets(dir / "models" / "evictable", "evictable");

        ModelManager* manager_ptr = nullptr;
        std::atomic<bool> check_unlock_on_destroy{false};
        std::atomic<int> destroyed_outside_lock{0};
        auto stub_factory = [&](const std::filesystem::path&) -> std::unique_ptr<IEngine> {
            return std::make_unique<StubLoadedEngine>([&] {
                if (check_unlock_on_destroy.load() && manager_ptr != nullptr) {
                    // 若析构仍持 mutex_，此处调用 cached_model_count() 会死锁。
                    (void)manager_ptr->cached_model_count();
                    destroyed_outside_lock.fetch_add(1);
                }
            });
        };

        ModelManager manager(
            dir / "models", "cpu", false, /*cache_limit=*/8,
            {
                {"active", "rvc", dir / "models" / "active"},
                {"pinned", "rvc", dir / "models" / "pinned"},
                {"idle", "rvc", dir / "models" / "idle"},
                {"moved", "rvc", dir / "v1" / "moved"},
                {"rebound", "rvc", dir / "v1" / "rebound"},
                {"evictable", "rvc", dir / "models" / "evictable"},
            },
            stub_factory);
        manager_ptr = &manager;

        // 0. 先加载 evictable 再切到 active，让 evictable 作为已加载空闲项滞留缓存，
        //    验证 reload_registry 淘汰时在释放 mutex_ 后才析构引擎。
        CHECK(manager.load_model("evictable"), "stub engine loads evictable model");
        {
            auto keep_evictable = manager.get_model("evictable");
            CHECK(manager.load_model("active"), "stub engine loads active model");
            CHECK(keep_evictable && keep_evictable->loaded(),
                  "evictable stays loaded while switching to active");
        }
        CHECK(manager.current_model() && manager.current_model()->id() == "active",
              "active becomes current_model");

        // 2. pinned 由外部 shared_ptr 持有（模拟活动流 worker 持有）。
        auto pinned = manager.get_model("pinned");
        CHECK(pinned && pinned->model_dir() == dir / "models" / "pinned"
              && pinned.use_count() == 2,
              "pinned model cached and externally held");

        // 3. idle 与 moved 仅缓存，释放局部 shared_ptr 后变为空闲。
        {
            auto idle = manager.get_model("idle");
            auto moved_v1 = manager.get_model("moved");
            CHECK(idle && moved_v1 && moved_v1->model_dir() == dir / "v1" / "moved",
                  "idle and moved_v1 enter cache");
        }
        CHECK(manager.cached_model_count() == 5,
              "all 5 models (active/evictable/pinned/idle/moved) reside in cache before reload");

        // 4. 热重载：移除 active/evictable/pinned/idle，变更 moved 路径到 v2，新增 fresh。
        check_unlock_on_destroy.store(true);
        const size_t count = manager.reload_registry({
            {"moved", "rvc", dir / "v2" / "moved"},
            {"fresh", "rvc", dir / "ext" / "fresh"},
        });
        check_unlock_on_destroy.store(false);
        CHECK(count == 2, "reload_registry returns new entry count");
        CHECK(destroyed_outside_lock.load() == 1,
              "evicted loaded engine is destroyed outside mutex_ lock");
        CHECK(manager.cached_model_count() == 2,
              "idle removed models and path-changed idle model are evicted, active/pinned kept");
        CHECK(manager.current_model() && manager.current_model()->id() == "active"
              && manager.current_model()->loaded(),
              "current_model_id_ is protected from eviction even when use_count == 1");
        CHECK(pinned.use_count() == 2,
              "externally held shared_ptr model stays alive in cache after reload");
        CHECK(manager.get_model("pinned") == nullptr && pinned.use_count() == 2,
              "removed pinned model is not returned by get_model and stays alive externally");
        CHECK(manager.get_model("active") == nullptr
              && manager.current_model() && manager.current_model()->id() == "active",
              "removed current model is not returned by get_model while current_model stays intact");
        CHECK(manager.get_model("idle") == nullptr,
              "evicted idle model is not found via models_dir fallback while registry is non-empty");

        // 5. 路径变更后的 moved 重新构造，指向新路径 v2。
        {
            auto moved_v2 = manager.get_model("moved");
            CHECK(moved_v2 && moved_v2->model_dir() == dir / "v2" / "moved",
                  "re-fetching path-changed model resolves to new directory");
            auto fresh = manager.get_model("fresh");
            CHECK(fresh && fresh->model_dir() == dir / "ext" / "fresh",
                  "newly registered model resolves to its registered path");
        }
        CHECK(manager.cached_model_count() == 4, "active + pinned + moved_v2 + fresh cached");

        // 6. 路径变更时被 pinned 保护的模型：重载时保护旧实例；释放后无需二次重载，
        //    直接 get_model 即可解析到新路径 v2；未释放时 get_model 也解析到新路径 v3 且不破坏旧实例。
        CHECK(manager.reload_registry({
                  {"rebound", "rvc", dir / "v1" / "rebound"},
                  {"fresh", "rvc", dir / "ext" / "fresh"},
              }) == 2,
              "reload registers rebound at v1");
        {
            auto pinned_v1 = manager.get_model("rebound");
            CHECK(pinned_v1 && pinned_v1->model_dir() == dir / "v1" / "rebound"
                  && pinned_v1.use_count() == 2,
                  "rebound v1 is cached and externally pinned");
            CHECK(manager.reload_registry({
                      {"rebound", "rvc", dir / "v2" / "rebound"},
                      {"fresh", "rvc", dir / "ext" / "fresh"},
                  }) == 2,
                  "reload repoints rebound to v2 while v1 is pinned");
            CHECK(pinned_v1.use_count() == 2 && pinned_v1->model_dir() == dir / "v1" / "rebound",
                  "pinned rebound v1 is protected during reload");
            pinned_v1.reset();
            // 释放后不再调用 reload_registry，直接 get_model 必须返回新路径 v2。
            auto rebound_v2 = manager.get_model("rebound");
            CHECK(rebound_v2 && rebound_v2->model_dir() == dir / "v2" / "rebound"
                  && rebound_v2.use_count() == 2,
                  "after releasing pinned v1, get_model resolves directly to v2 without second reload");

            // 仍持有 rebound_v2 时再次变路径到 v3，直接 get_model 返回 v3，旧 v2 句柄仍安全存活。
            CHECK(manager.reload_registry({
                      {"rebound", "rvc", dir / "v3" / "rebound"},
                      {"fresh", "rvc", dir / "ext" / "fresh"},
                  }) == 2,
                  "reload repoints rebound to v3 while v2 is pinned");
            auto rebound_v3 = manager.get_model("rebound");
            CHECK(rebound_v3 && rebound_v3->model_dir() == dir / "v3" / "rebound"
                  && rebound_v2->model_dir() == dir / "v2" / "rebound"
                  && rebound_v2.use_count() == 1,
                  "get_model serves v3 while old pinned v2 stays alive until caller releases it");
        }

        // 7. current_model_id_ 仍在注册表但路径变更时：保持现有已加载保护，不覆写为未加载实例。
        CHECK(manager.reload_registry({
                  {"active", "rvc", dir / "v2" / "active"},
                  {"fresh", "rvc", dir / "ext" / "fresh"},
              }) == 2,
              "reload repoints active to v2 while active is current_model");
        {
            auto current_active = manager.get_model("active");
            CHECK(current_active && current_active->loaded()
                  && current_active->model_dir() == dir / "models" / "active"
                  && manager.current_model() == current_active,
                  "current_model_id_ retains loaded instance on path change until switched");
        }

        // 8. 释放外部 pinned 句柄后再重载，pinned 变空闲并被清理。
        pinned.reset();
        CHECK(manager.reload_registry({{"fresh", "rvc", dir / "ext" / "fresh"}}) == 1,
              "reload keeps only fresh");
        CHECK(manager.cached_model_count() == 2,
              "released pinned and removed rebound are evicted; active and fresh remain");
        CHECK(manager.current_model() && manager.current_model()->id() == "active",
              "active remains current_model across repeated reloads");

        // 9. 清空注册表时，位于 models_dir 之外的空闲 fresh 被清理，active 仍受保护。
        CHECK(manager.reload_registry({}) == 0, "empty reload returns 0");
        CHECK(manager.cached_model_count() == 1
              && manager.current_model() && manager.current_model()->id() == "active",
              "empty reload evicts external-path idle cache while preserving active");

        manager_ptr = nullptr;
        std::filesystem::remove_all(dir);
    }

    std::printf("test_calibrate_control_plane_and_prechecks\n");
    {
        auto [session, backend] = make_session();

        // 1. 0-byte empty body MUST be rejected as InvalidArgument with data: null
        {
            CtlMessage empty_msg;
            empty_msg.type = MOZART_CTL_RVC_CALIBRATE;
            empty_msg.request_id = 101;
            const Reply r = parse_reply(session->handle(empty_msg));
            CHECK(r.status == "error" && r.code == MOZART_CTL_CODE_INVALID_ARGUMENT
                  && r.data.is_null() && backend->calibrate_calls.load() == 0,
                  "calibrate rejects 0-byte empty body with InvalidArgument and data=null");
        }

        // 2. Non-object and unknown-key bodies MUST be rejected with data: null
        for (const char* bad_json : {"null", "[]", "123", "\"{}\"", "not json", R"({"extra":1})"}) {
            CtlMessage bad_msg;
            bad_msg.type = MOZART_CTL_RVC_CALIBRATE;
            bad_msg.request_id = 102;
            const std::string s(bad_json);
            bad_msg.body.assign(s.begin(), s.end());
            const Reply r = parse_reply(session->handle(bad_msg));
            CHECK(r.status == "error" && r.code == MOZART_CTL_CODE_INVALID_ARGUMENT
                  && r.data.is_null() && backend->calibrate_calls.load() == 0,
                  (std::string("calibrate rejects ") + bad_json).c_str());
        }

        // 3. Before LoadModel -> NotLoaded with data: null
        {
            const Reply r = parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            CHECK(r.status == "error" && r.code == MOZART_CTL_CODE_NOT_LOADED
                  && r.data.is_null() && backend->calibrate_calls.load() == 0,
                  "calibrate before LoadModel returns NotLoaded");
        }

        // 4. Loaded model with no synthesis engine -> NotReady
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})));
        backend->allow_realtime = false;
        backend->allow_file = false;
        {
            const Reply r = parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            CHECK(r.status == "error" && r.code == MOZART_CTL_CODE_NOT_READY
                  && r.data.is_null() && backend->calibrate_calls.load() == 0,
                  "calibrate without synthesis engine returns NotReady");
        }
        backend->allow_realtime = true;
        backend->allow_file = true;

        // 5. Active realtime worker -> Busy
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, start_body(1)))).status == "ok",
              "start realtime stream before calibrate Busy check");
        {
            const Reply r = parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            CHECK(r.status == "error" && r.code == MOZART_CTL_CODE_BUSY
                  && r.data.is_null() && backend->calibrate_calls.load() == 0,
                  "calibrate during active realtime stream returns Busy");
        }
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));

        // 6. Active file worker -> Busy
        {
            nlohmann::json fb = start_body(1);
            fb["kind"] = "file";
            fb["total_frames"] = 10;
            CHECK(parse_reply(session->handle(make_message(
                      MOZART_CTL_RVC_START_STREAM, fb))).status == "ok",
                  "start file stream before calibrate Busy check");
            const Reply r = parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            CHECK(r.status == "error" && r.code == MOZART_CTL_CODE_BUSY
                  && r.data.is_null() && backend->calibrate_calls.load() == 0,
                  "calibrate during active file stream returns Busy");
            parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));
        }

        // 7. Concurrent calibration: GetStatus does not block; second calibrate / start / load returns Busy
        {
            backend->calibrate_delay_ms.store(150);
            std::atomic<bool> done{false};
            Reply async_reply;
            std::thread t([&] {
                async_reply = parse_reply(session->handle(make_message(
                    MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
                done.store(true);
            });
            while (backend->calibrate_calls.load() == 0) {
                std::this_thread::sleep_for(std::chrono::milliseconds(5));
            }
            const auto t0 = std::chrono::steady_clock::now();
            const Reply status_r = parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object())));
            const auto elapsed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                std::chrono::steady_clock::now() - t0).count();
            CHECK(status_r.status == "ok" && elapsed_ms < 80,
                  "GetStatus does not block while calibration is running");
            CHECK(parse_reply(session->handle(make_message(
                      MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())))
                      .code == MOZART_CTL_CODE_BUSY,
                  "concurrent second calibrate returns Busy");
            CHECK(parse_reply(session->handle(make_message(
                      MOZART_CTL_RVC_START_STREAM, start_body(1))))
                      .code == MOZART_CTL_CODE_BUSY,
                  "StartStream during active calibration returns Busy");
            CHECK(parse_reply(session->handle(make_message(
                      MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "qiqi"}})))
                      .code == MOZART_CTL_CODE_BUSY,
                  "LoadModel during active calibration returns Busy");
            CHECK(parse_reply(session->handle(make_message(
                      MOZART_CTL_RVC_UNLOAD_MODEL, nlohmann::json::object())))
                      .code == MOZART_CTL_CODE_BUSY,
                  "UnloadModel during active calibration returns Busy");
            t.join();
            backend->calibrate_delay_ms.store(0);
            CHECK(async_reply.status == "ok", "async calibration completed ok");
        }

        // 8. Ok schema check: exact 5 top-level keys + 8 diagnostics keys
        {
            const Reply ok = parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            CHECK(ok.status == "ok" && ok.code == MOZART_CTL_CODE_OK && ok.reason.empty(),
                  "calibrate Ok envelope matches contract");
            CHECK(ok.data.is_object() && ok.data.size() == 5
                  && ok.data.at("pitch_shift") == 4
                  && std::fabs(ok.data.at("index_rate").get<double>() - 0.5) < 1e-9
                  && std::fabs(ok.data.at("protect").get<double>() - 0.15) < 1e-9
                  && std::fabs(ok.data.at("rms_mix_rate").get<double>() - 0.25) < 1e-9,
                  "calibrate data carries exact 4 recommended parameters");
            const auto& diag = ok.data.at("diagnostics");
            CHECK(diag.is_object() && diag.size() == 8
                  && diag.at("voiced_frames") == 158
                  && diag.at("has_index") == true
                  && std::fabs(diag.at("user_median_f0_hz").get<double>() - 185.07) < 1e-6
                  && std::fabs(diag.at("target_f0_hz").get<double>() - 228.0) < 1e-6
                  && std::fabs(diag.at("voiced_duration_s").get<double>() - 1.58) < 1e-6
                  && std::fabs(diag.at("input_peak_dbfs").get<double>() - (-2.39)) < 1e-6
                  && std::fabs(diag.at("noise_floor_dbfs").get<double>() - (-49.59)) < 1e-6
                  && std::fabs(diag.at("snr_db").get<double>() - 26.33) < 1e-6,
                  "calibrate diagnostics carries exact 8 schema fields");
        }

        // 9. Error codes return data: null
        for (const auto& [st, expected_code] : std::vector<std::pair<CalibrateStatus, const char*>>{
                 {CalibrateStatus::NotReady, MOZART_CTL_CODE_NOT_READY},
                 {CalibrateStatus::InvalidArgument, MOZART_CTL_CODE_INVALID_ARGUMENT},
                 {CalibrateStatus::InferenceFailed, MOZART_CTL_CODE_INFERENCE_FAILED},
                 {CalibrateStatus::Internal, MOZART_CTL_CODE_INTERNAL},
             }) {
            backend->calibrate_status = st;
            backend->calibrate_reason = "numeric detail 12.34";
            const Reply err = parse_reply(session->handle(make_message(
                MOZART_CTL_RVC_CALIBRATE, nlohmann::json::object())));
            CHECK(err.status == "error" && err.code == expected_code
                  && !err.reason.empty() && err.data.is_null(),
                  (std::string("calibrate error ") + expected_code + " returns data=null").c_str());
        }
        backend->calibrate_status = CalibrateStatus::Ok;
    }

    std::printf("test_unload_model_gates_and_reload\n");
    {
        auto [session, backend] = make_session();
        // 1. Unload when already idle is idempotent Ok.
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_UNLOAD_MODEL, nlohmann::json::object()))).status == "ok"
              && backend->unload_calls.load() == 1,
              "unload_model on idle session succeeds idempotently");

        // 2. Load -> StartStream -> UnloadModel rejects Busy.
        const Reply loaded = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "alpha"}})));
        const uint64_t handle1 = loaded.data.at("model_handle").get<uint64_t>();
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, start_body(handle1)))).status == "ok",
              "start stream before unload Busy test");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_UNLOAD_MODEL, nlohmann::json::object())))
                  .code == MOZART_CTL_CODE_BUSY,
              "unload_model during active stream returns Busy");
        CHECK(backend->unload_calls.load() == 1
              && parse_reply(session->handle(make_message(
                     MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object())))
                     .data.at("state") == "streaming",
              "rejected unload_model leaves stream active");

        // 3. StopStream -> reject non-empty body -> UnloadModel Ok -> state is idle.
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_UNLOAD_MODEL, {{"extra", 1}})))
                  .code == MOZART_CTL_CODE_INVALID_ARGUMENT,
              "unload_model rejects unknown fields");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_UNLOAD_MODEL, nlohmann::json::object()))).status == "ok"
              && backend->unload_calls.load() == 2,
              "unload_model after StopStream succeeds");

        const Reply idle_status = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object())));
        CHECK(idle_status.data.at("state") == "idle"
              && idle_status.data.at("model_id").is_null()
              && idle_status.data.at("model_version").is_null()
              && idle_status.data.at("capabilities").empty(),
              "GetStatus returns idle with empty model metadata after UnloadModel");
        const Reply list_after_unload = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LIST_MODELS, nlohmann::json::object())));
        CHECK(list_after_unload.data.at("models")[0].at("loaded") == false,
              "ListModels reports loaded=false after UnloadModel");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, start_body(handle1))))
                  .code == MOZART_CTL_CODE_NOT_LOADED,
              "StartStream after UnloadModel returns NotLoaded");

        // 4. Reload after UnloadModel succeeds and can StartStream.
        const Reply reloaded = parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "alpha"}})));
        CHECK(reloaded.status == "ok", "reload after UnloadModel succeeds");
        const uint64_t handle2 = reloaded.data.at("model_handle").get<uint64_t>();
        CHECK(handle2 > handle1, "reloaded model gets fresh handle");
        CHECK(parse_reply(session->handle(make_message(
                  MOZART_CTL_RVC_START_STREAM, start_body(handle2)))).status == "ok",
              "StartStream succeeds after reload");
        parse_reply(session->handle(make_message(
            MOZART_CTL_RVC_STOP_STREAM, nlohmann::json::object())));
    }

    std::printf("test_model_manager_feature_extractor_and_backend_unload\n");
    {
        const auto dir = std::filesystem::temp_directory_path()
            / ("mozart-rvc-unload-" + std::to_string(::getpid()));
        std::filesystem::remove_all(dir);
        create_fake_model_assets(dir / "models" / "alpha", "alpha");
        create_fake_model_assets(dir / "models" / "beta", "beta");

        // 1. ModelManager::unload_all drops cached engines outside locks and allows reload.
        ModelManager* manager_ptr = nullptr;
        std::atomic<bool> check_unlock{false};
        std::atomic<int> destroyed_count{0};
        auto stub_factory = [&](const std::filesystem::path&) -> std::unique_ptr<IEngine> {
            return std::make_unique<StubLoadedEngine>([&] {
                if (check_unlock.load() && manager_ptr != nullptr) {
                    (void)manager_ptr->cached_model_count();
                    destroyed_count.fetch_add(1);
                }
            });
        };
        ModelManager manager(
            dir / "models", "cpu", false, /*cache_limit=*/2,
            {
                {"alpha", "rvc", dir / "models" / "alpha"},
                {"beta", "rvc", dir / "models" / "beta"},
            },
            stub_factory);
        manager_ptr = &manager;
        CHECK(manager.load_model("alpha"),
              "ModelManager loads alpha before unload_all");
        {
            auto keep_alpha = manager.get_model("alpha");
            CHECK(manager.load_model("beta"),
                  "ModelManager loads beta while alpha is pinned");
        }
        CHECK(manager.cached_model_count() == 2
              && manager.current_model() && manager.current_model()->id() == "beta",
              "ModelManager caches loaded models");
        check_unlock.store(true);
        manager.unload_all();
        check_unlock.store(false);
        CHECK(destroyed_count.load() == 2
              && manager.cached_model_count() == 0
              && manager.current_model() == nullptr,
              "ModelManager::unload_all evicts all models outside locks");
        CHECK(manager.load_model("alpha") && manager.current_model()->id() == "alpha",
              "ModelManager reloads cleanly after unload_all");
        manager.unload_all();
        manager_ptr = nullptr;

        // 2. FeatureExtractor lazy defer_realtime + release_all_engines + quality reload.
        FeatureExtractor extractor(
            dir / "missing_hubert.onnx", dir / "missing_rmvpe.onnx",
            "cpu", false, /*mock_hubert=*/true, /*mock_rmvpe=*/true,
            dir / "missing_rt_hubert.onnx", dir / "missing_rt_rmvpe.onnx",
            /*defer_quality=*/true, /*defer_realtime=*/true);
        auto info = extractor.runtime_info();
        CHECK(info["hubert_backend"] == "deferred"
              && info["realtime_hubert_backend"] == "deferred"
              && !extractor.is_hubert_loaded()
              && !extractor.supports_realtime_hubert_samples(32000)
              && !extractor.supports_realtime_rmvpe_frames(64),
              "FeatureExtractor defers quality and realtime engines on construction");

        std::vector<float> dummy_audio(1600, 0.0f);
        auto f0 = extractor.extract_f0(dummy_audio, 16000, "rmvpe");
        auto feats = extractor.extract_features(dummy_audio, 16000);
        CHECK(!f0.empty() && !feats.empty(),
              "FeatureExtractor extracts with lazy quality initialization");
        info = extractor.runtime_info();
        CHECK(info.find("hubert_backend") == info.end()
              || info["hubert_backend"] != "deferred",
              "FeatureExtractor marks quality engines initialized after extract");

        extractor.ensure_realtime_engines();
        info = extractor.runtime_info();
        CHECK(info.find("realtime_hubert_backend") == info.end()
              || info["realtime_hubert_backend"] != "deferred",
              "ensure_realtime_engines transitions realtime state from deferred");

        extractor.release_all_engines();
        info = extractor.runtime_info();
        CHECK(info["hubert_backend"] == "deferred"
              && info["realtime_hubert_backend"] == "deferred",
              "release_all_engines resets quality and realtime initialized state");

        // Re-extract after release_all_engines must re-initialize quality engines cleanly.
        auto f0_reload = extractor.extract_f0(dummy_audio, 16000, "rmvpe");
        CHECK(!f0_reload.empty(), "FeatureExtractor re-initializes quality engines after release_all_engines");
        info = extractor.runtime_info();
        CHECK(info.find("hubert_backend") == info.end()
              || info["hubert_backend"] != "deferred",
              "quality engines become initialized again on reload");

        // 3. InferenceBackend + StreamSession full LoadModel -> UnloadModel -> LoadModel lifecycle.
        std::atomic<int> backend_destroyed{0};
        InferenceBackendConfig cfg;
        cfg.models_dir = dir / "models";
        cfg.models = {{"alpha", "rvc", dir / "models" / "alpha"}};
        cfg.engine_factory = [&](const std::filesystem::path&) -> std::unique_ptr<IEngine> {
            return std::make_unique<StubLoadedEngine>([&] {
                backend_destroyed.fetch_add(1);
            });
        };
        StreamSession session(std::make_unique<InferenceBackend>(cfg));
        CHECK(parse_reply(session.handle(make_message(
                  MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "alpha"}}))).status == "ok",
              "InferenceBackend LoadModel succeeds");
        CHECK(parse_reply(session.handle(make_message(
                  MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object())))
                  .data.at("state") == "loaded",
              "InferenceBackend status is loaded before UnloadModel");
        CHECK(parse_reply(session.handle(make_message(
                  MOZART_CTL_RVC_UNLOAD_MODEL, nlohmann::json::object()))).status == "ok",
              "InferenceBackend UnloadModel succeeds");
        CHECK(backend_destroyed.load() >= 1,
              "InferenceBackend UnloadModel destroys loaded model engine");
        const Reply post_unload = parse_reply(session.handle(make_message(
            MOZART_CTL_RVC_GET_STATUS, nlohmann::json::object())));
        CHECK(post_unload.data.at("state") == "idle"
              && post_unload.data.at("model_id").is_null()
              && post_unload.data.at("capabilities").empty(),
              "InferenceBackend GetStatus reports idle after UnloadModel");
        CHECK(parse_reply(session.handle(make_message(
                  MOZART_CTL_RVC_LIST_MODELS, nlohmann::json::object())))
                  .data.at("models")[0].at("loaded") == false,
              "InferenceBackend ListModels reports loaded=false after UnloadModel");
        CHECK(parse_reply(session.handle(make_message(
                  MOZART_CTL_RVC_LOAD_MODEL, {{"model_id", "alpha"}}))).status == "ok",
              "InferenceBackend reloads model cleanly after UnloadModel");

        std::filesystem::remove_all(dir);
    }

    std::printf("test_wire_roundtrip_and_version_gate\n");
    {
        // 真实 socket 往返：serve 线程 + 裸 socket 客户端。
        const auto dir = std::filesystem::temp_directory_path()
            / ("mozart-rvc-ctl-" + std::to_string(::getpid()));
        std::filesystem::remove_all(dir);
        std::filesystem::create_directories(dir);
        const auto path = dir / "rvc.sock";
        CtlListener listener(path);
        auto [session, backend] = make_session();
        std::atomic<bool> stop{false};
        std::thread server([&] { session->serve(listener, stop); });

        const int fd = connect_client(path);
        const std::string body = R"({"model_id":"qiqi"})";
        CHECK(send_frame(fd, MOZART_CTL_MAGIC, MOZART_CTL_VERSION,
                        MOZART_CTL_RVC_HELLO, 11,
                        reinterpret_cast<const uint8_t*>(body.data()),
                        body.size()) > 0,
              "hello frame sent");
        uint8_t buffer[MOZART_CTL_HEADER_BYTES + MOZART_CTL_MAX_BODY_BYTES];
        ssize_t n = recv_frame(fd, buffer, sizeof(buffer), 2000);
        CHECK(n > 0, "hello reply arrives");
        ReplyHeader header = parse_frame(buffer, n);
        CHECK(header.version == MOZART_CTL_VERSION
              && header.type == MOZART_CTL_RVC_HELLO
              && header.request_id == 11,
              "reply echoes version, type and request_id");
        CHECK(parse_reply(header.body).data.at("version") == kRvcVersion,
              "wire hello body carries the version");

        // RVC_RELOAD_REGISTRY 线上往返：回显 0x0309、request_id 与 count。
        const std::string reload_body =
            R"({"models":[{"id":"wire-model","path":"/tmp/wire-model"}]})";
        CHECK(send_frame(fd, MOZART_CTL_MAGIC, MOZART_CTL_VERSION,
                        MOZART_CTL_RVC_RELOAD_REGISTRY, 15,
                        reinterpret_cast<const uint8_t*>(reload_body.data()),
                        reload_body.size()) > 0,
              "reload registry frame sent");
        n = recv_frame(fd, buffer, sizeof(buffer), 2000);
        CHECK(n > 0, "reload registry reply arrives");
        header = parse_frame(buffer, n);
        CHECK(header.version == MOZART_CTL_VERSION
              && header.type == MOZART_CTL_RVC_RELOAD_REGISTRY
              && header.request_id == 15
              && parse_reply(header.body).status == "ok"
              && parse_reply(header.body).data.at("count") == 1,
              "wire reload registry echoes type, request_id and count");

        // RVC_CALIBRATE 线上往返：0 字节体被拒、LoadModel 后 {} 成功并回显 0x030A 与 request_id。
        CHECK(send_frame(fd, MOZART_CTL_MAGIC, MOZART_CTL_VERSION,
                         MOZART_CTL_RVC_CALIBRATE, 16, nullptr, 0) > 0,
              "calibrate 0-byte frame sent");
        n = recv_frame(fd, buffer, sizeof(buffer), 2000);
        CHECK(n > 0, "calibrate 0-byte reply arrives");
        header = parse_frame(buffer, n);
        CHECK(header.type == MOZART_CTL_RVC_CALIBRATE && header.request_id == 16
              && parse_reply(header.body).code == MOZART_CTL_CODE_INVALID_ARGUMENT
              && parse_reply(header.body).data.is_null(),
              "wire calibrate rejects 0-byte body with InvalidArgument and data=null");

        const std::string load_body = R"({"model_id":"wire-model"})";
        CHECK(send_frame(fd, MOZART_CTL_MAGIC, MOZART_CTL_VERSION,
                         MOZART_CTL_RVC_LOAD_MODEL, 17,
                         reinterpret_cast<const uint8_t*>(load_body.data()),
                         load_body.size()) > 0,
              "wire load model before calibrate sent");
        n = recv_frame(fd, buffer, sizeof(buffer), 2000);
        CHECK(n > 0 && parse_reply(parse_frame(buffer, n).body).status == "ok",
              "wire load model ok");

        const std::string cal_body = "{}";
        CHECK(send_frame(fd, MOZART_CTL_MAGIC, MOZART_CTL_VERSION,
                         MOZART_CTL_RVC_CALIBRATE, 18,
                         reinterpret_cast<const uint8_t*>(cal_body.data()),
                         cal_body.size()) > 0,
              "wire calibrate {} frame sent");
        n = recv_frame(fd, buffer, sizeof(buffer), 2000);
        CHECK(n > 0, "wire calibrate reply arrives");
        header = parse_frame(buffer, n);
        const Reply cal_reply = parse_reply(header.body);
        CHECK(header.version == MOZART_CTL_VERSION
              && header.type == MOZART_CTL_RVC_CALIBRATE
              && header.request_id == 18
              && cal_reply.status == "ok"
              && cal_reply.data.at("diagnostics").size() == 8,
              "wire calibrate echoes type, request_id and 8-field diagnostics");

        // RVC_UNLOAD_MODEL 线上往返：回显 0x030B，状态回到 idle。
        const std::string unload_body = "{}";
        CHECK(send_frame(fd, MOZART_CTL_MAGIC, MOZART_CTL_VERSION,
                         MOZART_CTL_RVC_UNLOAD_MODEL, 19,
                         reinterpret_cast<const uint8_t*>(unload_body.data()),
                         unload_body.size()) > 0,
              "wire unload model sent");
        n = recv_frame(fd, buffer, sizeof(buffer), 2000);
        CHECK(n > 0, "wire unload model reply arrives");
        header = parse_frame(buffer, n);
        CHECK(header.version == MOZART_CTL_VERSION
              && header.type == MOZART_CTL_RVC_UNLOAD_MODEL
              && header.request_id == 19
              && parse_reply(header.body).status == "ok",
              "wire unload model echoes type, request_id and ok");
        CHECK(send_frame(fd, MOZART_CTL_MAGIC, MOZART_CTL_VERSION,
                         MOZART_CTL_RVC_GET_STATUS, 20, nullptr, 0) > 0,
              "wire get status after unload sent");
        n = recv_frame(fd, buffer, sizeof(buffer), 2000);
        CHECK(n > 0
              && parse_reply(parse_frame(buffer, n).body).data.at("state") == "idle",
              "wire status reports idle after UnloadModel");

        // 版本不兼容：拒绝应答后断链。
        CHECK(send_frame(fd, MOZART_CTL_MAGIC, MOZART_CTL_VERSION + 1,
                        MOZART_CTL_RVC_HELLO, 12, nullptr, 0) > 0,
              "mismatched-version frame sent");
        n = recv_frame(fd, buffer, sizeof(buffer), 2000);
        CHECK(n > 0, "version rejection reply arrives");
        header = parse_frame(buffer, n);
        CHECK(parse_reply(header.body).code == MOZART_CTL_CODE_UNSUPPORTED,
              "version mismatch is refused with a reason");
        n = recv_frame(fd, buffer, sizeof(buffer), 2000);
        CHECK(n == 0, "connection is closed after refusal");
        ::close(fd);

        // 新连接：坏帧（坏魔数）直接断链；未知命令回 UnknownCommand。
        const int fd2 = connect_client(path);
        send_frame(fd2, 0xDEAD'BEEFu, MOZART_CTL_VERSION,
                   MOZART_CTL_RVC_HELLO, 13, nullptr, 0);
        n = recv_frame(fd2, buffer, sizeof(buffer), 2000);
        CHECK(n == 0, "bad-magic frame closes the connection");
        ::close(fd2);

        const int fd3 = connect_client(path);
        CHECK(send_frame(fd3, MOZART_CTL_MAGIC, MOZART_CTL_VERSION, 0x0F00, 14,
                         nullptr, 0) > 0,
              "unknown-command frame sent");
        n = recv_frame(fd3, buffer, sizeof(buffer), 2000);
        header = parse_frame(buffer, n);
        CHECK(n > 0
              && parse_reply(header.body).code == MOZART_CTL_CODE_UNKNOWN_COMMAND,
              "unknown command answered over the wire");
        ::close(fd3);

        stop = true;
        server.join();
        std::filesystem::remove_all(dir);
    }

    if (g_fail) {
        std::printf("\n%d test(s) FAILED\n", g_fail);
        return 1;
    }
    std::printf("\nall tests passed\n");
    return 0;
}
