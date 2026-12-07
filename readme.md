纯代理服务。支持的代理方式/协议有：纯tcp反向代理，http代理协议，socks5代理协议，内网穿透，私有WebSocket协议。

* [tcp反向代理](docs/tcp.md)
* [socks5](docs/socks5.md)
* [http](docs/http.md)
* [内网穿透](docs/intranet.md)
* [私有WebSocket](docs/pws.md)

# 起因
笔者曾有需要搭建一套代理服务。因为这玩意儿网上按说已经烂大街了的，所以笔者一开始想直接用网上的各种已有实现，如[v2ray](https://github.com/233boy/v2ray)、[goproxy](https://github.com/snail007/goproxy)等等。

调研了一圈后发现，这类代理服务，部署的时候都有一个要求：需要机器root权限。

很不幸，笔者没有机器root权限（啥奇葩场景你想，你仔细想……）

最后死活找不到不需要root权限也能部署的，一怒之下，干脆自己研究这些代理协议，自己撸一个，就有了本项目

# 特性
* 单个可执行文件，无需安装运行时，无需root权限
* 支持 Windows / macOS / Linux / Android / 容器
* 桌面端自带图形界面，能看各代理的实时连接情况
* 容器/服务器端自带管理页面，登录后可看连接情况、管理访问凭据

# 部署

各平台的发行包在 [Release](https://github.com/lvq410/Proxy/releases) 里下载，解压后按需修改
`config/application.yml`。所有平台的配置格式完全一致。

## Windows / macOS

1. 从 Release 下载对应平台的压缩包，解压
1. 双击可执行文件即打开界面
1. 在界面里点「启动」拉起代理，或勾选「App 启动后自动开启代理」

> **macOS 首次运行**：程序未做代码签名，系统会提示"无法验证开发者"。
> 在 Finder 里**右键点击 → 打开 → 仍要打开**即可，之后就能正常双击了。

## Linux（服务器）

1. 从 Release 下载对应架构的压缩包，解压
1. 根据需要调整 `config/application.yml`
1. 以代理模式运行：`./proxy --agent config/application.yml`

后台运行可用 `nohup` 或写成 systemd unit。

## Android

1. 从 Release 下载 `proxy-2.0.0-arm64.apk` 安装（仅支持 arm64 设备，近年机型都是）
1. 打开 App，选择配置文件（或直接用内置模板）
1. 点「启动」，代理在后台以常驻通知的形式运行

> 安装时可能提示"未知来源"，需要在系统设置里允许安装非应用商店的 apk。

## docker

镜像为 `lvq410/proxy:{version}` [hub.docker](https://hub.docker.com/r/lvq410/proxy)

```sh
# 准备配置
mkdir -p /path/to/proxy/config
cp application.yml /path/to/proxy/config/

docker run -d --name proxy \
  --network=host \
  --restart=unless-stopped \
  -v /path/to/proxy/config:/app/config:ro \
  -v /path/to/proxy/data:/app/data \
  lvq410/proxy:{version} --agent /app/config/application.yml
```

说明：

* **必须加 `--agent`**：容器里没有图形界面，只能以代理模式启动
* 建议 `--network=host`：代理要监听多个端口，也要保留客户端源地址，host 模式最省事
* `/app/data` 建议挂出来：登录凭据存在这里，容器重建后不会丢

**容器里的管理页面**：需要在配置里显式指定 `admin.port`，
否则只开本机 Unix socket，容器外访问不到。

```yaml
admin:
  port: 8080
  host: 0.0.0.0
```

之后浏览器访问 `http://<host>:8080/` 即可。首次启动会在日志里打印管理员 token：

```
管理员token(仅本次打印,请立即保存并在管理界面重置):
   xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
```