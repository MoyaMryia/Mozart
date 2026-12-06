#!/usr/bin/env bash
# 本地与 CI 共用的检查命令。依赖安装留在 workflow 中。
#   tools/ci-local.sh <repo|lint|docs|native|rust|adapter|web> 运行一个阶段
#   tools/ci-local.sh --staged                        提交前检查，pre-commit hook 调用
#   tools/ci-local.sh all                             依次运行全部阶段
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

MAX_TRACKED_BYTES=$((5 * 1024 * 1024))

# 阶段名与触发路径（扩展正则，匹配暂存文件路径）。
NATIVE_PATHS='^(core|pre|enhance|rvc|daemon|api|tests|aec3|cmake)/|^CMake(Lists\.txt|Presets\.json)$|^tools/(model/|ci-local\.sh$)'
RUST_PATHS='^(core|dsp|pre|daemon|ctl|asr|tts|bridge|web-adapter|finder|aec3)/|^Cargo\.toml$|^Cargo\.lock$|^tools/(ci-local|deploy-jetson|install-jetson-systemd|jetson-e2e|jetson-unit-test|jetson-aec-acoustic)\.sh$'
WEB_PATHS='^web/'

skip() { echo "跳过 $1：$2" >&2; }

stage_repo() {
    local fails=0

    # 索引必须与忽略规则一致：被忽略却仍在跟踪的文件说明规则或索引有一方错了。
    local drift
    drift=$(git ls-files -i -c --exclude-standard || true)
    if [ -n "$drift" ]; then
        echo "以下文件被 .gitignore 忽略但仍在索引中：" >&2
        echo "$drift" >&2
        echo "取消跟踪（git rm --cached）或修正规则。" >&2
        fails=1
    fi

    # 单个跟踪文件不超过上限：按索引中的 blob 体积判断，工作区与暂存区不一致时也能拦住。
    local big
    big=$(git ls-files -s | while read -r mode sha stage path; do
        [ -n "$sha" ] || continue
        size=$(git cat-file -s "$sha" 2>/dev/null || echo 0)
        if [ "$size" -gt "$MAX_TRACKED_BYTES" ]; then
            awk -v s="$size" -v p="$path" 'BEGIN { printf "  %.1f MiB  %s\n", s / 1048576, p }'
        fi
    done)
    if [ -n "$big" ]; then
        echo "以下跟踪文件超过 5 MiB，请移到仓外并加入 .gitignore：" >&2
        echo "$big" >&2
        fails=1
    fi

    [ "$fails" -eq 0 ] || exit 1
    echo "仓库卫生：通过（$(git ls-files | wc -l) 个跟踪文件）" >&2
}

stage_lint() {
    bash tools/lint.sh "$@"
}

# 引用失效最常见的成因是代码改了文件名而文档没跟着改，所以每次提交都跑，不按路径触发。
# 它读工作区，不做 require_clean：否则每次提交都要求整份 docs/ 无未暂存改动。
stage_docs() {
    python3 tools/check-docs.py
}

stage_native() {
    if [ ! -f CMakeLists.txt ]; then
        skip native "没有 CMakeLists.txt"
        return 0
    fi
    python3 tools/model/test_export_sculptor_onnx.py
    python3 tools/model/test_realtime_chain_params.py
    python3 tools/model/test_import_model.py
    cmake --preset host-debug
    cmake --build --preset host-debug --parallel 2
    if ctest_list=$(ctest --preset host-debug -N 2>/dev/null) && grep -q 'Test #' <<<"$ctest_list"; then
        ctest --preset host-debug
    else
        skip native "没有注册的 ctest 用例"
    fi
}

check_runtime_scripts() {
    bash -n tools/deploy-jetson.sh
    bash -n tools/install-jetson-systemd.sh
    bash -n tools/jetson-e2e.sh
    bash -n tools/jetson-unit-test.sh
    bash -n tools/jetson-aec-acoustic.sh
}

build_adapter_fixtures() {
    cargo build -p mozart-daemon -p mozart-ctl -p mozart-web-adapter --bins
    cargo build -p mozart-core --examples
}

stage_rust() {
    check_runtime_scripts
    if [ ! -f Cargo.toml ]; then
        skip rust "没有 Cargo.toml"
        return 0
    fi
    if [ -z "${MOZART_AEC3_LIB_DIR:-}" ] && [ -e build/host-debug/aec3/libmozart_aec3.so ]; then
        export MOZART_AEC3_LIB_DIR="$PWD/build/host-debug/aec3"
        export LD_LIBRARY_PATH="$MOZART_AEC3_LIB_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    fi
    cargo check --workspace
    build_adapter_fixtures
    cargo build -p mozart-daemon --example enhance_stub
    cargo test --workspace
}

stage_adapter() {
    check_runtime_scripts
    build_adapter_fixtures
    cargo check -p mozart-web-adapter
    cargo test -p mozart-web-adapter
}

stage_web() {
    if [ ! -f web/package.json ]; then
        skip web "web/package.json 不存在"
        return 0
    fi
    npm --prefix web test
    npm --prefix web run build
    if [ "${MOZART_WEB_BROWSER:-0}" = 1 ]; then
        npm --prefix web run test:browser
    fi
    if [ -n "${MOZART_WEB_LIVE_URL:-}" ]; then
        npm --prefix web run test:live
    fi
}

# 测试读取工作区。检查范围内的工作区必须与暂存区一致，结果才对应将要提交的内容。
require_clean() {
    local paths="$1" dirty
    dirty=$({ git diff --name-only; git ls-files --others --exclude-standard; } | grep -E "$paths" || true)
    if [ -n "$dirty" ]; then
        echo "以下文件有未暂存或未跟踪的改动。暂存、还原或移走后再提交：" >&2
        echo "$dirty" >&2
        exit 1
    fi
}

run_stage() {
    case "$1" in
        repo) stage_repo ;;
        lint) stage_lint ;;
        docs) stage_docs ;;
        native) stage_native ;;
        rust) stage_rust ;;
        adapter) stage_adapter ;;
        web) stage_web ;;
        *) echo "未知阶段：$1" >&2; exit 2 ;;
    esac
}

staged() {
    local changed base
    changed=$(git diff --cached --name-only)
    [ -n "$changed" ] || exit 0

    base=HEAD
    git rev-parse -q --verify HEAD >/dev/null || base=
    stage_lint --staged ${base:+--base-ref "$base"}
    stage_docs

    local name paths
    for name in native rust web; do
        case $name in
            native) paths=$NATIVE_PATHS ;;
            rust) paths=$RUST_PATHS ;;
            web) paths=$WEB_PATHS ;;
        esac
        if grep -qE "$paths" <<<"$changed"; then
            require_clean "$paths"
            echo "== $name ==" >&2
            # 测试读取工作区，不读暂存区索引。
            ( unset GIT_INDEX_FILE GIT_PREFIX; run_stage "$name" )
        fi
    done
}

case "${1:---staged}" in
    --staged) staged ;;
    all) for s in repo lint docs native rust adapter web; do echo "== $s ==" >&2; run_stage "$s"; done ;;
    *) run_stage "$1" ;;
esac
