#!/bin/bash
# 交叉编译 honk-core 到 Android ARM64（API 30、动态 Bionic、静态 libc++）。
# 需要 Rust aarch64-linux-android、Android NDK、CMake 和 ci/ebpf-objects.sh 所用的 BPF 工具链。
set -eo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
SRC="$ROOT/src"
TOOL="$ROOT/toolchain"
export PATH="$TOOL:$HOME/.cargo/bin:$PATH"

find_ndk() {
    local dir candidates
    mapfile -t candidates < <(
        printf '%s\n' "${ANDROID_NDK_HOME:-}" "${ANDROID_NDK_ROOT:-}"
        printf '%s\n' "$HOME"/.local/share/android/ndk/* | sort -Vr
        printf '%s\n' "$HOME"/Android/Sdk/ndk/* | sort -Vr
    )
    for dir in "${candidates[@]}"; do
        if [[ -x "$dir/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android30-clang" ]]; then
            (cd "$dir" && pwd)
            return
        fi
    done
    echo '未找到支持 arm64 API 30 的 Android NDK，请设置 ANDROID_NDK_HOME 或 ANDROID_NDK_ROOT。' >&2
    return 1
}
ANDROID_NDK_HOME="$(find_ndk)"

cd "$SRC"
# 先校验/构建多对象 eBPF 产物（honk-ebpf / honk-host / honk-tun + .receipt），
# 避免交叉编译环境变量干扰 nightly BPF 构建。
if [ -x "$SRC/ci/ebpf-objects.sh" ] || [ -f "$SRC/ci/ebpf-objects.sh" ]; then
    if ! sh "$SRC/ci/ebpf-objects.sh" verify legacy-tc >/dev/null 2>&1; then
        echo "[build.sh] 构建 eBPF 对象（honk-ebpf / honk-host / honk-tun）..."
        # BPF BTF line-info otherwise embeds absolute source and Cargo registry paths.
        RUSTC_WRAPPER="$TOOL/rustc-remap-wrapper" \
        HONK_EBPF_SOURCE_ROOT="$SRC" \
            sh "$SRC/ci/ebpf-objects.sh" build legacy-tc
    fi
fi

export ANDROID_NDK_HOME ANDROID_NDK_ROOT="$ANDROID_NDK_HOME"
LLVM="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64"
export SOURCE_ROOT="$ROOT"
export CC_aarch64_linux_android="$TOOL/aarch64-linux-android-clang"
export CXX_aarch64_linux_android="$TOOL/aarch64-linux-android-clang++"
export AR_aarch64_linux_android="$LLVM/bin/llvm-ar"
export RANLIB_aarch64_linux_android="$LLVM/bin/llvm-ranlib"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TOOL/aarch64-linux-android-link"
export CMAKE_TOOLCHAIN_FILE_aarch64_linux_android="$TOOL/android-arm64.cmake"
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_linux_android="--target=aarch64-linux-android30 --sysroot=$LLVM/sysroot"
# 锁定的 boring-sys 从这个目标变量读取 cargo:rustc-link-lib。
export BORING_BSSL_RUST_CPPLIB_aarch64_linux_android=c++_static
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/build --remap-path-prefix=$ROOT=/src --remap-path-prefix=$ANDROID_NDK_HOME=/ndk"

# 当 HONK_DOONA_DIR 未显式指定时，若 src/target/doona-* 已拉取则自动复用；
# 仓库自带 webui/ 时优先本地构建以保留 Android 核心更新入口；仅缺少本地 webui/ 且设置 FETCH_DOONA=1 时拉取上游预构建。
if [ -z "${HONK_DOONA_DIR:-}" ]; then
    if [ "${FETCH_DOONA:-0}" = "1" ] && [ ! -f "$(dirname "$SRC")/webui/package.json" ] && [ -x "$SRC/ci/fetch-doona.sh" ]; then
        HONK_DOONA_DIR="$("$SRC/ci/fetch-doona.sh")"
        export HONK_DOONA_DIR
    elif [ -f "$(dirname "$SRC")/webui/package.json" ]; then
        WEBUI_DIR="$(cd "$(dirname "$SRC")/webui" && pwd)"
        PNPM_BIN="$(command -v pnpm || true)"
        if [ -z "$PNPM_BIN" ] && [ -x "$HOME/.local/bin/pnpm" ]; then
            PNPM_BIN="$HOME/.local/bin/pnpm"
        fi
        if [ -n "$PNPM_BIN" ] && command -v node >/dev/null 2>&1; then
            if [ ! -d "$WEBUI_DIR/node_modules" ]; then
                (cd "$WEBUI_DIR" && "$PNPM_BIN" install --frozen-lockfile)
            fi
            if [ ! -d "$WEBUI_DIR/apps/lite/node_modules" ]; then
                (cd "$WEBUI_DIR/apps/lite" && "$PNPM_BIN" install --frozen-lockfile)
            fi
            if [ "${REBUILD_WEBUI:-0}" = "1" ] || [ ! -f "$WEBUI_DIR/dist/index.html" ] || [ ! -f "$WEBUI_DIR/dist/.vite/bundled-packages.json" ]; then
                (cd "$WEBUI_DIR" && "$PNPM_BIN" build)
            fi
            if [ "${REBUILD_WEBUI:-0}" = "1" ] || [ ! -f "$WEBUI_DIR/apps/lite/dist/index.html" ] || [ ! -f "$WEBUI_DIR/apps/lite/dist/.vite/bundled-packages.json" ]; then
                (cd "$WEBUI_DIR" && "$PNPM_BIN" -C "$WEBUI_DIR/apps/lite" build)
            fi
            STAGE_DOONA="$SRC/target/doona-embedded"
            for edition in main lite; do
                if [ "$edition" = "main" ]; then
                    DIST_DIR="$WEBUI_DIR/dist"
                    OUT_DIR="$STAGE_DOONA"
                else
                    DIST_DIR="$WEBUI_DIR/apps/lite/dist"
                    OUT_DIR="${STAGE_DOONA}-lite"
                fi
                rm -rf "$OUT_DIR"
                mkdir -p "$OUT_DIR"
                cp -a "$DIST_DIR"/. "$OUT_DIR"/
                rm -rf "$OUT_DIR/fonts" "$OUT_DIR/.vite"
                cp "$WEBUI_DIR/LICENSE" "$WEBUI_DIR/NOTICE" "$WEBUI_DIR/README.md" "$WEBUI_DIR/README.en.md" "$OUT_DIR"/
                (cd "$WEBUI_DIR" && node tools/notices.mjs "$OUT_DIR" "$DIST_DIR/.vite/bundled-packages.json")
            done
            HONK_DOONA_DIR="$STAGE_DOONA"
            export HONK_DOONA_DIR
        fi
    fi
    if [ -z "${HONK_DOONA_DIR:-}" ]; then
        for cand in "$SRC"/target/doona-[0-9]*; do
            if [ -d "$cand" ] && [ -d "${cand}-lite" ]; then
                HONK_DOONA_DIR="$cand"
                export HONK_DOONA_DIR
                break
            fi
        done
    fi
fi

# 当 HONK_DOONA_DIR 指向已拉取的 doona 资源（及 -lite 同级目录）时启用 native-ui（内嵌 Doona），
# 否则启用 native-api（仍支持通过 experimental.native_api.ui 指定本地目录加载 Doona）。
if [ -n "${HONK_DOONA_DIR:-}" ] && [ -d "$HONK_DOONA_DIR" ] && [ -d "${HONK_DOONA_DIR}-lite" ]; then
    FEATURES="ebpf,rprx,clash-api,native-ui,socket-protect"
else
    FEATURES="ebpf,rprx,clash-api,native-api,socket-protect"
fi
cargo build --release -p honk-core --no-default-features --features "$FEATURES" \
    --target aarch64-linux-android "$@"

OUT="$SRC/target/aarch64-linux-android/release/honk-core"
echo
echo "================ 构建完成 ================"
ls -lh "$OUT"
file "$OUT"
LC_ALL=C readelf -hlWd "$OUT" | awk '
    $1 == "Type:" { print; dyn = ($2 == "DYN") }
    $1 == "Machine:" { print; arm = ($2 == "AArch64") }
    /Requesting program interpreter/ { print; interp = ($NF == "/system/bin/linker64]") }
    $1 == "GNU_RELRO" { print; relro = 1 }
    /\(FLAGS\)/ { print; now = /BIND_NOW/ }
    /\(FLAGS_1\)/ { print; pie = /NOW/ && /PIE/ }
    $1 == "LOAD" { print "  LOAD Align", $NF; load = 1; if ($NF != "0x4000") bad = 1 }
    /\(NEEDED\)/ {
        print
        if ($NF == "[libc.so]") bionic = 1
        if ($NF !~ /^\[lib(c|m|dl)\.so\]$/) bad = 1
    }
    /\((RPATH|RUNPATH)\)/ { print; paths = bad = 1 }
    END {
        if (!paths) print "  RPATH/RUNPATH: none"
        if (bad || !dyn || !arm || !interp || !relro || !now || !pie || !load || !bionic) {
            print "Android ELF 校验失败" > "/dev/stderr"
            exit 1
        }
    }
'
