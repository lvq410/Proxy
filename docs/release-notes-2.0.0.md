完整重写 1.x 的实现，协议与配置格式保持兼容。1.x 的配置文件可以不改直接使用。

## 下载

| 平台 | 文件 | 说明 |
|---|---|---|
| Windows | `proxy-x86_64-pc-windows-msvc.zip` | 解压后双击 `proxy.exe` |
| macOS（Apple Silicon） | `proxy-aarch64-apple-darwin.zip` | 解压后双击 `Proxy.app` |
| macOS（Intel） | `proxy-x86_64-apple-darwin.zip` | 同上 |
| Linux x86_64 | `proxy-x86_64-unknown-linux-musl.tar.gz` | 静态二进制，无外部依赖 |
| Linux ARM64 | `proxy-aarch64-unknown-linux-musl.tar.gz` | 同上 |
| Android | `proxy-2.0.0-arm64.apk` | arm64 设备 |

> **macOS 首次打开**会提示"无法验证开发者"（未做代码签名）。
> 在 Finder 里右键点击 → 打开 → 仍要打开，只需一次。

> **不确定 Mac 是哪种芯片？** 终端里跑 `uname -m`：
> 输出 `arm64` 用 aarch64 包，输出 `x86_64` 用 Intel 包。

## 这一版有什么不同

**单个可执行文件，不需要装任何运行时。** 1.x 要求有 Java 环境，现在解压就能跑。

**桌面端有图形界面。** 能看每个代理的实时连接数、上下行流量、转发规则、DNS 缓存。
关窗口会缩到系统托盘继续运行，右键托盘图标里的「退出」才真正结束。

**容器/服务器端有管理页面。** 配置里指定 `admin.port` 后，浏览器访问
`http://<host>:<port>/`，功能与桌面端界面基本一致，另外含访问凭据管理。

**资源占用低了一个数量级。** 同样跑 20 个并发数据库连接：
1.x 常驻内存 277 MB，2.0 是 4.5 MB；容器镜像从 266 MB 降到 13.7 MB。

**偶发断线的问题修了。** 如果 1.x 时代遇到过"网络时不时断一下"，
原因是 DNS 查询偶发超时导致连接直接失败。2.0 加了 DNS 缓存，
解析失败时沿用上一次的结果，不再断连。

## 从 1.x 升级

`config/application.yml` 可以直接沿用；`users.json` 里的用户凭据也继续有效，
原有 token 不用重新分发。

需要留意的变化：

* **命令行参数变了**：不带参数是打开图形界面，代理模式要加 `--agent`
  （`./proxy --agent config/application.yml`）
* **不再支持 Spring Boot Admin** —— 那套注册协议是 Spring 专属的
* **Prometheus 端点移除**：`/actuator/prometheus` 不再存在，探活请用 `/health`
* **容器里管理端口要显式配置** `admin.port`，否则只开本机 Unix socket，
  容器外访问不到

## 已知限制

* macOS 包未做代码签名，首次打开需要右键 → 打开
* Android 只提供 arm64 版本，不支持 32 位或 x86 模拟器
* 只提供 64 位二进制，不支持 32 位系统
