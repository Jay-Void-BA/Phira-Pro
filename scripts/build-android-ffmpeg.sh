#!/bin/bash
# 为 Android arm64-v8a 交叉编译带 libx264 的静态 ffmpeg CLI。
#
# 用途：把 ffmpeg 一起打进 APK（作为 jniLibs 下的 `libffmpeg.so`），
# 这样谱面渲染页在手机上也能直接出片，不依赖系统里的 ffmpeg。
#
# 用法：scripts/build-android-ffmpeg.sh <输出文件路径>
#   例：scripts/build-android-ffmpeg.sh app/build/ffmpegJniLibs/arm64-v8a/libffmpeg.so
#   （Gradle 的 `ffmpegNdkBuild` 任务会自动调用本脚本）
#
# 依赖：Android NDK（默认 $ANDROID_NDK_HOME 或 $ANDROID_HOME/ndk/27.2.12479018）、
#       网络（首次运行下载 x264 与 ffmpeg 源码）、make。
#
# 缓存：源码与中间产物放在 target/android-ffmpeg。CI 的 Rust 缓存会把这个目录连同
# target/ 一起恢复，恢复出来的可能是残缺状态（目录在但解压不完整、prefix 里没有
# 库文件）。每一层都按“产物文件是否可用”判断，而不是“目录是否存在”，残缺时重新做
# 这一步，因此缓存部分命中不会让构建失败。
set -euo pipefail

OUT=${1:-}
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
NDK=${ANDROID_NDK_HOME:-${ANDROID_HOME:-$HOME/Android/Sdk}/ndk/27.2.12479018}
TOOLCHAIN=$NDK/toolchains/llvm/prebuilt/linux-x86_64
API=26
WORK=${PHIRA_FFMPEG_BUILD_DIR:-$ROOT/target/android-ffmpeg}
SRC=$WORK/src
PREFIX=$WORK/prefix
JOBS=${JOBS:-$(nproc)}

X264_DIR=$SRC/x264-stable
FFMPEG_DIR=$SRC/ffmpeg-7.1.1

# configure 和 make 的输出写到各自的日志里，只在失败时才显示，避免刷屏。
# 失败时把日志尾部打出来：CI 的 runner 随任务销毁，留在里面的日志等于丢失。
show_log() {
  local log=$1
  if [ -s "$log" ]; then
    echo "--- $log（最后 40 行）" >&2
    tail -n 40 "$log" >&2
  else
    echo "--- $log 为空" >&2
  fi
}

fail() {
  echo "[ffmpeg] 失败：$*" >&2
  exit 1
}

# 用法错误只在真正执行时报告，被 source 加载函数时不会触发。
require_output() {
  [ -n "$OUT" ] || fail "用法: $0 <输出文件路径>"
}

# 跑一条构建命令，失败时连日志一起打出来。
run_logged() {
  local log=$1
  shift
  if ! "$@" >"$log" 2>&1; then
    show_log "$log"
    fail "$*"
  fi
}

# 下载并解压源码，用目录里的 configure 判断是否完整；残缺就清掉重来。
# $1 源码目录  $2 下载地址  $3 临时压缩包名  $4 显示名
ensure_source() {
  local dir=$1 url=$2 archive=$3 name=$4
  if [ -f "$dir/configure" ]; then
    return 0
  fi
  echo "[ffmpeg] 下载 $name"
  rm -rf "$dir" "$SRC/$archive"
  curl -fsSL --retry 3 -o "$SRC/$archive" "$url" || fail "下载 $name"
  tar xf "$SRC/$archive" -C "$SRC" || fail "解压 $name"
  rm -f "$SRC/$archive"
  [ -f "$dir/configure" ] || fail "$name 解压后缺少 configure：$dir"
}

main() {
  require_output
  if [ ! -x "$TOOLCHAIN/bin/aarch64-linux-android$API-clang" ]; then
    fail "找不到 NDK 工具链：$TOOLCHAIN"
  fi

  mkdir -p "$PREFIX" "$SRC" "$(dirname "$OUT")"

  export CC="$TOOLCHAIN/bin/aarch64-linux-android$API-clang"
  export CXX="$TOOLCHAIN/bin/aarch64-linux-android$API-clang++"
  export AR="$TOOLCHAIN/bin/llvm-ar"
  export NM="$TOOLCHAIN/bin/llvm-nm"
  export RANLIB="$TOOLCHAIN/bin/llvm-ranlib"
  export STRIP="$TOOLCHAIN/bin/llvm-strip"
  export PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig"
  export PKG_CONFIG_LIBDIR="$PREFIX/lib/pkgconfig"
  export PATH="$TOOLCHAIN/bin:$PATH"

  ensure_source "$X264_DIR" \
    https://code.videolan.org/videolan/x264/-/archive/stable/x264-stable.tar.bz2 \
    x264.tar.bz2 "x264"

  if [ ! -f "$PREFIX/lib/libx264.a" ]; then
    echo "[ffmpeg] 编译 x264"
    cd "$X264_DIR"
    run_logged "$WORK/x264-configure.log" ./configure --prefix="$PREFIX" --host=aarch64-linux-android \
      --cross-prefix="$TOOLCHAIN/bin/llvm-" --sysroot="$TOOLCHAIN/sysroot" \
      --enable-static --enable-pic --disable-cli --disable-opencl \
      --extra-cflags="-O2 -fPIC"
    run_logged "$WORK/x264-make.log" make -j"$JOBS"
    run_logged "$WORK/x264-install.log" make install
  fi
  [ -f "$PREFIX/lib/libx264.a" ] || fail "x264 编译后没有产出 $PREFIX/lib/libx264.a"

  ensure_source "$FFMPEG_DIR" \
    https://ffmpeg.org/releases/ffmpeg-7.1.1.tar.xz \
    ffmpeg.tar.xz "ffmpeg 7.1.1"

  if [ ! -x "$WORK/ffmpeg-arm64" ]; then
    echo "[ffmpeg] 编译 ffmpeg"
    cd "$FFMPEG_DIR"
    run_logged "$WORK/ffmpeg-configure.log" ./configure \
      --prefix="$PREFIX" \
      --target-os=android --arch=aarch64 --cpu=armv8-a \
      --enable-cross-compile --sysroot="$TOOLCHAIN/sysroot" \
      --cc="$CC" --cxx="$CXX" --ar="$AR" --ranlib="$RANLIB" --nm="$NM" --strip="$STRIP" \
      --enable-static --disable-shared --enable-pic \
      --enable-ffmpeg --disable-ffplay --disable-ffprobe \
      --disable-doc --disable-avdevice --disable-postproc --disable-network --disable-debug \
      --disable-autodetect \
      --enable-libx264 --enable-gpl \
      --extra-cflags="-I$PREFIX/include -O2 -fPIC" \
      --extra-ldflags="-L$PREFIX/lib" \
      --extra-libs="-lm"
    run_logged "$WORK/ffmpeg-make.log" make -j"$JOBS" ffmpeg
    [ -f ffmpeg ] || fail "ffmpeg 编译后没有产出可执行文件"
    cp ffmpeg "$WORK/ffmpeg-arm64"
    "$STRIP" --strip-all "$WORK/ffmpeg-arm64"
  fi
  [ -x "$WORK/ffmpeg-arm64" ] || fail "缺少 $WORK/ffmpeg-arm64"

  cp "$WORK/ffmpeg-arm64" "$OUT"
  chmod 755 "$OUT"
  echo "[ffmpeg] 完成：$OUT（$(du -h "$OUT" | cut -f1)）"
}

# 被 source 时只提供函数，便于测试单独调用 ensure_source 等。
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
