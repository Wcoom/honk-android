# Honk for Android (`honk-android`)

将基于 Linux eBPF 的新一代透明代理核心 **[daeuniverse/honk](https://github.com/daeuniverse/honk)** 完整移植至 **Android ARM64（Linux 5.4+ / 5.10+ / GKI 6.1+ / 6.6+ / 6.18+）** 平台，深度集成官方原版 **BoxProxy**（`com.boxproxy.box`，已原生支持 `honk` 核心与本仓库更新源，发布贴：<https://t.me/zero_o0/341>）与内嵌 **[Zakkaus/doona](https://github.com/Zakkaus/doona)** 原生面板。

> **免刷机、零环境变量、单二进制开箱即用**：全程仅在 `/data` 用户空间与内核 eBPF 子系统运行，无需刷写任何系统/boot 分区镜像。

---

## 核心特性

| 模块 | 状态与说明 |
| --- | --- |
| **全系 Linux 5.4+ / 5.10+ / GKI 6.1+ / 6.6+ / 6.18+ eBPF 数据面** | 内置现代与 `compat-5x` 双 eBPF 对象并按内核能力自动选择：GKI 6.1+ / 6.6+ / 6.18+ 走 `BTF_FUNC_GLOBAL` + `freplace` + `sk_lookup`（6.6+ 原生 TCX，6.1–6.5 Netlink `clsact`）；Linux 5.4 / 5.10 / 5.15+ 自动切至 `compat-5x`（10 阶段尾调用 + 分片编译型尾调用路由规避 ARM64 `kcalloc` `ENOTSUPP` + 纯 TGID 绕行 + `daens` `xt_TPROXY`，详见 [`ANDROID-DATAPATH.md`](./ANDROID-DATAPATH.md)） |
| **Android 网络栈自适配与低功耗待机** | 启动时自动将根 cgroup legacy BPF 钩子无损升级为 `BPF_F_ALLOW_MULTI`（`< 5.7` 以 `AllowMultiple` 共存）；6.1+ 采用 `DAE_BYPASS_MARK=0x10000000` + `sk->sk_mark` 免疫高通 `qcom_qos_reset_POSTROUTING` 抹标，`compat-5x` 采用 `SOCKET_IDENTITY` 纯 TGID 绕过；`wan_interface: auto` + `NetworkEpoch` 动态跟踪 Wi-Fi ↔ 5G 切换并清理失效会话，`UdpPool` 自动恢复 `netd` `SOCK_DESTROY` (`ECONNRESET`)；息屏待机 CPU 治理降幅 **-83.6%** |
| **完整 UDP / QUIC 透明代理 & 内核追踪** | 支持完整 UDP / HTTP3 (QUIC) 透明转发、节点评分 QUIC 探测，并新增 ARM64 `kprobe`/`kretprobe` 内核 UDP 接收跟踪回退（解决 GKI 6.1+ / 6.6+ `fentry` `ENOTSUPP` 问题） |
| **数据路径实时健康校验** | 通过 `BPF_PROG_QUERY` 与 Netlink `cls_bpf` 实时核查 cgroup、`daens` `sk_lookup` 与 TC 链，Doona 面板数据路径完整显示 **`活动 / 已附加 / 健康`** |
| **官方原版 BoxProxy 原生支持** | 已正式**取消自维护的 Rust 重构版 BoxProxy / `boxctl`（同步解决 `#6`、`#7`）**，全面回归官方原版 **BoxProxy（`com.boxproxy.box`，`>= 26.12.14.dfd5404` / `v386`，官方链接：<https://t.me/zero_o0/341>）**；官方客户端内置的 `boxctl` 与核心更新器已原生支持 `honk` 核心、`ebpf` 模式、Doona 面板及 `Wcoom/honk-android` 在线更新 |
| **双面板无缝协同** | BoxProxy 原生「面板」使用本机 Clash API（`127.0.0.1:9090`），首页「WebUI」打开内嵌 Doona（`http://127.0.0.1:9527/ui/`）。Doona 基于 `Zakkaus/doona` 的 `a421682f`（`0.1.0-rc.10`），标准版与 Lite 版均保留 Android 核心在线更新入口。 |
| **双端核心在线更新** | 内核 Native API `/api/v1/x-honk/core/update`（Doona **设置 → 核心更新**）与官方 BoxProxy **工具 → 更新核心** 均原生对接 `Wcoom/honk-android` GitHub Releases，支持 SHA-256 与 ELF64 校验后原子替换并分离自重启 |
| **上游核心同步** | `daeuniverse/honk` 主线同步至 `69b7d088`，修复热重载后探活结果停止更新、跨订阅重复节点导致地理数据更新失败等问题，优化 UDP 批量接收、WireGuard 和 TUN 多流下载。详见 [未发布记录](./CHANGELOG.md#unreleased-2026-12-29)。 |
| **USB 共享网络免劫持** | 内核 `wan_egress_l3` 自动放行 `rndis0`/`ncm0`/`usb0` 转发包，默认配置放行 `dnsmasq`，开启 USB 热点不劫持宿主电脑流量 |

---

## 快速安装

> **从 v1.0.17 或更早版本升级**：新版首次启动会把状态库升级到 v5。请先停服并备份原核心和 `honk/data/state/` 整个目录，降级时需一起恢复。详见[更新与回退](./GUIDE.md#5-如何更新或彻底卸载)。

- **官方 BoxProxy 客户端**：前往官方渠道下载安装 **`BoxProxy-26.12.14.dfd5404-arm64-v8a.apk`**（或更新版本，`com.boxproxy.box`，`v386`）：<https://t.me/zero_o0/341>
- **`honk-core` 核心成品**：前往 **[GitHub Releases](https://github.com/Wcoom/honk-android/releases/latest)** 下载 `honk-android-arm64`，或直接在官方 BoxProxy 内通过 **工具 → 更新核心 → Honk** 一键拉取。
- **人类零基础分步教程**：请阅读 **[`GUIDE.md`](./GUIDE.md)**。
- **AI 助手全自动部署 Skill**：请将 **[`skill/honk-android/SKILL.md`](./skill/honk-android/SKILL.md)** 提供给 Antigravity / Claude Code / Cursor / Codex / Gemini CLI，即可自动完成环境体检、配置迁移、推送安装与全链路验证。

### Release 资产说明

下表对应当前主线的构建配置。已发布版本的构建信息见[更新日志](./CHANGELOG.md)。

| 文件 | 说明 |
| --- | --- |
| `honk-android-arm64` | 面向 Android 11–18 的 ARM64 核心（honk `69b7d088`），动态链接 Google Bionic，最低 API 30，按 16 KB 对齐。内置现代与 `compat-5x` eBPF 对象以及 Doona `a421682f` 标准版和 Lite 版面板。 |
| `config.example.dae` | 脱敏的 Android 分流配置模板，含国内直连、DNS、去广告、WebRTC 防泄漏和地理数据下载设置。 |
| `SHA256SUMS.txt` | 所有发布产物的 SHA-256 校验值 |

> 官方配套客户端 APK（`BoxProxy-26.12.14.dfd5404-arm64-v8a.apk`，SHA-256 `66985aff0a88699cf57e88184c2356f98808140876ee32c34ffd3031261f8c51`）请直接从官方发布渠道 <https://t.me/zero_o0/341> 获取，不再由本仓库二次打包分发。

---

## 从源码交叉编译

`build.sh` 用 Android NDK 构建 `aarch64-linux-android`（API 30），动态链接系统 Bionic，静态链接 C++ 运行库。ELF 的所有 `LOAD` 段均按 16 KB（`0x4000`）对齐，兼容 4 KB 和 16 KB 页设备。

守护进程已取消 `tokio-rt-worker` 的 4 线程上限，默认按系统可用并行度使用多核。将 `HONK_WORKER_THREADS` 设为正整数即可指定线程数，优先级高于 `TOKIO_WORKER_THREADS`。

### 环境依赖（Linux x86_64 宿主）

- Rust `1.100.0` 与 `aarch64-linux-android` 目标，可用 `rustup target add --toolchain 1.100.0 aarch64-linux-android` 安装目标。
- Android NDK（本次使用 r29），需包含 `aarch64-linux-android30-clang`。脚本依次查找 `ANDROID_NDK_HOME`、`ANDROID_NDK_ROOT`、`~/.local/share/android/ndk/*` 和 `~/Android/Sdk/ndk/*`。
- eBPF 工具链 `nightly-2026-10-20`、`rust-src`、`llvm-tools` 和 `bpf-linker`，用于构建 `honk-ebpf`、`honk-ebpf-compat`、`honk-host` 和 `honk-tun`。
- 宿主机需有 CMake、Clang、libclang、`file` 和 `readelf`。本地构建 `webui/` 需 Node.js 与 `pnpm`，拉取预构建面板需 `curl`。
- 可选的 `stackmap.py` 栈深检查需 Python 3、`llvm-readelf-18` 和 `llvm-objdump-18`。

### 1. 一键编译 `honk-core`（自动校验/构建 eBPF 与内嵌 Doona 原生面板）

```bash
# 自动校验或构建 eBPF 对象，嵌入 Doona 标准版与 Lite 版，并检查 Android ELF
# 默认本地构建 webui/ 以保留核心更新入口。仅缺少本地面板时可设 FETCH_DOONA=1 拉取上游预构建版本
./build.sh
# 产物位于 src/target/aarch64-linux-android/release/honk-core
```

### 2. 单独重新编译与校验 eBPF 对象

发布前先执行以下步骤，再运行 `./build.sh`。BPF 构建独立于核心的 `RUSTFLAGS`，需单独映射路径，避免调试信息带入构建机用户名。

```bash
CARGO_TARGET_BPFEL_UNKNOWN_NONE_RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$PWD/src=/src" sh src/ci/ebpf-objects.sh build legacy-tc
sh src/ci/ebpf-objects.sh verify legacy-tc
# 按入口估算调用链栈深（不超过 512 字节），例如：
python3 stackmap.py src/crates/honk-ebpf/target/bpfel-unknown-none/release/prebuilt/honk-ebpf wan_egress_l3
python3 stackmap.py src/crates/honk-ebpf/target/bpfel-unknown-none/release/prebuilt/honk-ebpf-compat honk_compat_wan_egress_tcp_post
```

---

## 仓库目录结构

```text
honk-android/
├── src/                  honk 完整源码（同步上游 main 69b7d088）+ Android 适配与上游 Issue 修复
├── webui/                嵌入式 Doona 原生前端（同步上游 Zakkaus/doona a421682f + 核心更新扩展）
├── toolchain/            Android NDK 的 Bionic 编译、链接包装器和 CMake 配置，另保留历史 musl 包装器
├── lib/                  供历史 musl 工具链使用的 ARM64 静态库
├── config/               脱敏后的 Android 推荐配置模板（config.example.dae）
├── patches/              相对上游基线导出的独立补丁文件（honk-android.patch）
├── skill/honk-android/   标准化 AI Agent 自动部署与排障 Skill（含一键部署脚本）
├── build.sh              构建 eBPF 与 WebUI，交叉编译 Android API 30 核心并校验 ELF
├── vtest.sh              手机端快速验证 eBPF Verifier 辅助脚本
├── stackmap.py           静态分析 eBPF 调用链栈深与指令数工具
├── setup-cgroup.sh       手工升级根 cgroup legacy BPF 钩子备用脚本（已内置进 honk-core）
├── GUIDE.md              人类使用与部署完全指南
├── ANDROID-DATAPATH.md   Android Linux 5.4+/5.10+ compat-5x 与 GKI 6.1/6.6 eBPF 数据面根因与解法分析
├── PATCHES.md            对上游 honk 的改动技术清单
├── PROGRESS.md           完整研发、压测与验证记录
└── CHANGELOG.md          版本发布日志
```

---

## 安全漏洞披露

如发现安全相关问题，请优先通过本仓库的 **[GitHub Security Advisories / Private Vulnerability Reporting](https://github.com/Wcoom/honk-android/security/advisories/new)** 私密通道提交，避免在公开 Issue 中直接披露未修复的利用细节。

---

## 贡献者（Contributors）

感谢所有为 `honk-android` 提供代码提交、下游优化与深度 Issue 反馈排查的贡献者（按类别列出）：

### 仓库维护与核心移植

- **[@Wcoom](https://github.com/Wcoom)**：项目创建与维护、Android Linux 5.4+ / 5.10+ / GKI 6.1+ / 6.6+ / 6.18+ eBPF 数据面移植、上游主线合并与全链路真机适配。

### 下游优化引入

- **[@reigadegr](https://github.com/reigadegr)**（[`reigadegr/honk-android`](https://github.com/reigadegr/honk-android)）：`--store db` 在未显式声明 `global.data_dir` 时自动对齐 `--data-dir`、交叉编译包装器补齐 C/C++ 依赖 `-ffile-prefix-map` 消除宿主机绝对路径泄漏、CI 支持 `workflow_dispatch` 手动触发。
- **[@zhongluo3543](https://github.com/zhongluo3543)**（[`zhongluo3543-job/honk-android`](https://github.com/zhongluo3543-job/honk-android)）：IPv4/IPv6 双栈独立 `auto` WAN 默认路由探测、绑定与 sysctl 生效，路由/地址/策略规则 netlink 事件即时触发 eBPF 接管核验，DNS 缓存持久化状态准确上报，以及 `config.example.dae` WebRTC STUN/TURN 端口扩展。
- **[@xuanmojinxue](https://github.com/xuanmojinxue)**（[`xuanmojinxue/KiteCore`](https://github.com/xuanmojinxue/KiteCore)）：`auto` 模式过滤 `DOWN` 网卡并在 `fib_trie` 回退中优先选择 `UP+RUNNING` 网卡，将 LAN 自保护检查范围收窄至实际绑定的 `lan_roots` 消除蜂窝/WAN 误报。

### Issues 反馈与问题排查

- **[@isou142](https://github.com/isou142)**（[#1](https://github.com/Wcoom/honk-android/issues/1)）：反馈并对照定位 GKI 6.6 下 `lan_ingress_l2` 544B 栈超限问题。
- **[@cty109163](https://github.com/cty109163)**（[#2](https://github.com/Wcoom/honk-android/issues/2)）：反馈并协助定位 GKI 6.1 无 TCX 环境下 `wan_egress_l3` 超过 1M Verifier 指令上限问题。
- **[@acker91](https://github.com/acker91)**（[#3](https://github.com/Wcoom/honk-android/issues/3)）：提出开箱即用安装与集成体验建议。
- **[@yu06816](https://github.com/yu06816)**（[#4](https://github.com/Wcoom/honk-android/issues/4)、[#7](https://github.com/Wcoom/honk-android/issues/7)、[#8](https://github.com/Wcoom/honk-android/issues/8)）：系统性反馈 LAN UDP `direct(must)` 过期丢包、非 Android cgroup 兼容、冻结根表错误链、UB/单测/CI/CRLF 规范、旧版自研 `boxbpf` 配置问题及安全披露渠道建议。
- **[@jingde-air](https://github.com/jingde-air)**（[#6](https://github.com/Wcoom/honk-android/issues/6)）：反馈旧版自研 `boxctl` 停止核心误报问题。
- **[@WanKing208](https://github.com/WanKing208)**（[#9](https://github.com/Wcoom/honk-android/issues/9)）：详细复现并反馈 `/api/v1/connections` 与 Clash API `/connections` 部分连接 `chain=[]`、`rule_expression=null`、`chain_source`/`rule_source=unknown` 归属丢失问题。
- **[@bhazheng](https://github.com/bhazheng)**（[#10](https://github.com/Wcoom/honk-android/issues/10)）：详尽抓包、反汇编 `bpftool prog dump xlated` 并追踪 `daens` / `wlan2`（Pixel 7 `bcmdhd4389`）计数器，精准协助定位 `dae0_ingress` `PACKET_BROADCAST` 误设与 `veth` 回复 headroom 不足触发 `HOST_SFH_LLC` flowring 死锁问题。

---

## 致谢与开源协议

- 上游透明代理核心：[daeuniverse/honk](https://github.com/daeuniverse/honk)
- 原生 Web 控制面板：[Zakkaus/doona](https://github.com/Zakkaus/doona)
- Android 官方客户端：[BoxProxy](https://t.me/zero_o0/341)

本项目遵循上游 **[GNU General Public License v3.0 (GPL-3.0)](./LICENSE)** 开源协议。
