# 构建阶段：静态链接 musl，产物可直接放进 scratch 镜像
#
# 注意 --no-default-features：GUI 依赖 eframe/winit（需要 X11/Wayland 头文件），
# 容器里既不需要也编不过，因此关掉 gui feature。
FROM rust:1-slim AS build

RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add x86_64-unknown-linux-musl

WORKDIR /src
COPY Cargo.toml Cargo.lock* ./
COPY src ./src
COPY assets ./assets
COPY config ./config

RUN cargo build --release --no-default-features --target x86_64-unknown-linux-musl

# 运行阶段：scratch + 静态二进制，镜像约 10MB
FROM scratch

# wss / ldaps 需要根证书
COPY --from=build /etc/ssl/certs /etc/ssl/certs

WORKDIR /app
COPY --from=build /src/target/x86_64-unknown-linux-musl/release/proxy /app/proxy
COPY --from=build /src/config/application.yml /app/config/application.yml

# 管理接口默认走 Unix socket，不占端口。
# 只有配置了 LocalToken 认证器时才会额外监听 TCP（供浏览器打开 /author/）
# EXPOSE 8080

# 容器里没有图形环境，必须显式走代理模式
ENTRYPOINT ["/app/proxy", "--agent", "/app/config/application.yml"]
