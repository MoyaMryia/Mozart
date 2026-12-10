// 控制信封契约：C 头的尺寸、字节序与命令号分段必须与 Rust 镜像一致。
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <fstream>

#include "mozart/ctl.h"

static_assert(sizeof(mozart_ctl_header_t) == MOZART_CTL_HEADER_BYTES);
static_assert(MOZART_CTL_HEADER_BYTES == 16);
static_assert(MOZART_CTL_VERSION == 1);
static_assert(MOZART_CTL_MAX_BODY_BYTES == 65536);
static_assert(MOZART_CTL_DAEMON_HELLO == 0x0101);
static_assert(MOZART_CTL_DAEMON_SPEECH_CLEAR == 0x0109);
static_assert(MOZART_CTL_DAEMON_FILE_SUBMIT == 0x0110);
static_assert(MOZART_CTL_DAEMON_FILE_PAUSE == 0x0111);
static_assert(MOZART_CTL_DAEMON_FILE_RESUME == 0x0112);
static_assert(MOZART_CTL_DAEMON_FILE_CANCEL == 0x0113);
static_assert(MOZART_CTL_DAEMON_FILE_FETCH == 0x0114);
static_assert(MOZART_CTL_DAEMON_FILE_STATUS == 0x0115);
static_assert(MOZART_CTL_DAEMON_FILE_LIST == 0x0116);
static_assert(MOZART_CTL_DAEMON_MODEL_LIST == 0x0117);
static_assert(MOZART_CTL_DAEMON_RESTART == 0x0118);
static_assert(MOZART_CTL_DAEMON_DEVICE_LIST == 0x0119);
static_assert(MOZART_CTL_DAEMON_CONFIG_SET == 0x011A);
static_assert(MOZART_CTL_DAEMON_CONFIG_GET == 0x011B);
static_assert(MOZART_CTL_DAEMON_SERVICES_START == 0x0123);
static_assert(MOZART_CTL_DAEMON_SERVICES_STOP == 0x0124);
static_assert(MOZART_CTL_DAEMON_MIC_MIXER_SET == 0x0125);
static_assert(MOZART_CTL_DAEMON_MODEL_META_GET == 0x0126);
static_assert(MOZART_CTL_DAEMON_MODEL_META_SET == 0x0127);
static_assert(MOZART_CTL_DAEMON_MODEL_IMPORT_SUBMIT == 0x0128);
static_assert(MOZART_CTL_DAEMON_MODEL_IMPORT_STATUS == 0x0129);
static_assert(MOZART_CTL_DAEMON_MODEL_IMPORT_CANCEL == 0x012A);
static_assert(MOZART_CTL_DAEMON_MODEL_REMOVE == 0x012B);
static_assert(MOZART_CTL_DAEMON_MODEL_RELOAD == 0x012C);
static_assert(MOZART_CTL_DAEMON_MODEL_AVATAR_FETCH == 0x012D);
static_assert(MOZART_CTL_DAEMON_RVC_CALIBRATE == 0x012E);
static_assert(MOZART_CTL_DAEMON_FINDER_WAKE == 0x012F);
static_assert(MOZART_CTL_DAEMON_MODEL_IMPORT_BATCH_SUBMIT == 0x0130);
static_assert(MOZART_CTL_PRE_GET_STATUS == 0x0204);
static_assert(MOZART_CTL_PRE_SPEECH_STOP == 0x0205);
static_assert(MOZART_CTL_PRE_SET_CAPTURE_GAIN == 0x020B);
static_assert(MOZART_CTL_PRE_SET_MIC_MIXER == 0x020C);
static_assert(MOZART_CTL_PRE_SET_DENOISE == 0x020D);
static_assert(MOZART_CTL_RVC_GET_STATUS == 0x0306);
static_assert(MOZART_CTL_RVC_LIST_MODELS == 0x0307);
static_assert(MOZART_CTL_RVC_SET_PARAMS == 0x0308);
static_assert(MOZART_CTL_RVC_RELOAD_REGISTRY == 0x0309);
static_assert(MOZART_CTL_RVC_CALIBRATE == 0x030A);
static_assert(MOZART_CTL_RVC_UNLOAD_MODEL == 0x030B);
static_assert(MOZART_CTL_ASR_HELLO == 0x0401);
static_assert(MOZART_CTL_ASR_GET_STATUS == 0x0402);
static_assert(MOZART_CTL_BRIDGE_HELLO == 0x0501);
static_assert(MOZART_CTL_BRIDGE_GET_STATUS == 0x0502);
static_assert(MOZART_CTL_BRIDGE_TRANSLATE_SET == 0x0503);
static_assert(MOZART_CTL_BRIDGE_SPEECH_SET == 0x0504);
static_assert(MOZART_CTL_BRIDGE_SPEECH_STOP == 0x0505);
static_assert(MOZART_CTL_BRIDGE_SPEECH_CLEAR == 0x0506);
static_assert(MOZART_CTL_TTS_HELLO == 0x0601);
static_assert(MOZART_CTL_TTS_GET_STATUS == 0x0602);
static_assert(MOZART_CTL_TTS_LOAD_MODEL == 0x0603);
static_assert(MOZART_CTL_TTS_UNLOAD_MODEL == 0x0604);
static_assert(MOZART_CTL_TTS_JOB_SUBMIT == 0x0610);
static_assert(MOZART_CTL_TTS_JOB_REPLY == 0x0611);
static_assert(MOZART_CTL_TTS_JOB_STOP == 0x0612);

int main() {
    const mozart_ctl_header_t header{
        MOZART_CTL_MAGIC, MOZART_CTL_VERSION, MOZART_CTL_DAEMON_HELLO, 7, 3};

    const auto* bytes = reinterpret_cast<const unsigned char*>(&header);
    if (std::memcmp(bytes, "MCTL", 4) != 0) {
        std::fprintf(stderr, "magic byte order mismatch\n");
        return 1;
    }
    if (header.version != 1 || header.type != MOZART_CTL_DAEMON_HELLO ||
        header.request_id != 7 || header.body_len != 3) {
        std::fprintf(stderr, "header field layout mismatch\n");
        return 2;
    }

    // 共享夹具对拍：ctl_hello.bin（DAEMON_HELLO 请求，已知 request_id，体 {}）
    // 与 Rust 侧 core/tests/frame_fixture.rs 读同一文件；gen_frame_fixture 生成。
    const mozart_ctl_header_t hello{
        MOZART_CTL_MAGIC, MOZART_CTL_VERSION, MOZART_CTL_DAEMON_HELLO, 0x01020304u, 2};
    unsigned char expect[MOZART_CTL_HEADER_BYTES + 2];
    std::memcpy(expect, &hello, MOZART_CTL_HEADER_BYTES);
    expect[MOZART_CTL_HEADER_BYTES] = '{';
    expect[MOZART_CTL_HEADER_BYTES + 1] = '}';
    const std::filesystem::path fixture =
        std::filesystem::path(MOZART_FRAME_FIXTURE_DIR) / "ctl_hello.bin";
    std::ifstream file(fixture, std::ios::binary | std::ios::ate);
    if (!file) {
        std::fprintf(stderr, "cannot open fixture %s\n", fixture.c_str());
        return 3;
    }
    const std::streamoff size = file.tellg();
    if (size != static_cast<std::streamoff>(sizeof(expect))) {
        std::fprintf(stderr, "ctl_hello.bin size mismatch\n");
        return 3;
    }
    unsigned char got[sizeof(expect)];
    file.seekg(0);
    file.read(reinterpret_cast<char*>(got), size);
    if (std::memcmp(got, expect, sizeof(expect)) != 0) {
        std::fprintf(stderr, "ctl_hello.bin does not match C header serialization\n");
        return 3;
    }

    std::printf("mozart-control-contract\n");
    return 0;
}
