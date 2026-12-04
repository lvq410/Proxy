#!/bin/sh
# 多端构建辅助脚本。
#
# 说明：Rust 不像 Java 那样“一处编译处处运行”，需要按 target 分别编译。
# 但本项目本来就是多端分发，一次配置好 CI 矩阵即可，产物是**免运行时的单个二进制**，
# 比“需要装 JRE 的 jar”更适合手机端与容器端。
#
# 用法：
#   ./scripts/build.sh                 # 当前平台 release
#   ./scripts/build.sh x86_64-unknown-linux-musl
#   ./scripts/build.sh all             # 尝试构建本机已安装 target 的全部平台

set -e

TARGETS_ALL="x86_64-unknown-linux-musl aarch64-unknown-linux-musl x86_64-apple-darwin aarch64-apple-darwin x86_64-pc-windows-msvc aarch64-linux-android"

build_one() {
    target="$1"
    echo ">>> 构建 $target"
    if [ -n "$target" ]; then
        rustup target add "$target" >/dev/null 2>&1 || true
        cargo build --release --target "$target"
        out="target/$target/release/proxy"
    else
        cargo build --release
        out="target/release/proxy"
    fi
    echo "    产物: $out"
}

case "${1:-}" in
    "" ) build_one "" ;;
    all )
        for t in $TARGETS_ALL; do
            build_one "$t" || echo "    [跳过] $t 编译失败（多半是缺少交叉工具链）"
        done
        ;;
    * ) build_one "$1" ;;
esac
