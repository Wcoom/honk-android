# Changelog

## Unreleased (2026-12-29)

### 上游同步、Android 动态链接与多核调度

- 同步 [daeuniverse/honk `3c38c326..69b7d088`](https://github.com/daeuniverse/honk/compare/3c38c326...69b7d088) 的 15 笔提交。修复热重载后探活结果停止更新（`#677`）、跨订阅重复节点导致地理数据更新失败（`#678`）、Hysteria2 跳端口节点 ID 变化（`#682`）和 TUN 停机与故障日志问题（`#689`）。UDP 复用接收缓冲区和描述符，WireGuard 批量收发并按需唤醒。Netstack 减少冗余 TCP 窗口更新，BBR 区分随机丢包与拥塞。独立 TUN 的 TSO 队列在多个 Direct TCP 下载间分摊预算，连接槽位复用后仍能回收已中止的旧流。
- Android 11–18 的 ARM64 构建从静态 musl + `jemalloc` 切换到 Google Bionic 动态链接（`aarch64-linux-android`，API 30，NDK r29），使用系统分配器，静态链接 C++ 运行库。适配 Bionic ABI、守护进程 Direct UDP 旁路和 BoringSSL 系统 CA 路径。
- 取消 Android `tokio-rt-worker` 的 4 线程上限，默认使用系统可用并行度。调整 Tokio 的 I/O 轮询批量和阻塞线程空闲保留时间。帮助、版本、配置校验和 Clash 子命令均在创建多线程池前处理。无缓存和订阅落盘需求时跳过定时维护，减少 DNS UDP 请求结束时的锁争用。

### 构建与验证

- **Android 产物** `src/target/aarch64-linux-android/release/honk-core`，49,959,480 B（约 48 MiB），SHA-256 为 `6fe50330bf33acbb2ee2234a21b269726f44af3bee94c2f6b56150d008014a5e`。
  - `ELF 64-bit LSB pie executable, ARM aarch64, dynamically linked, interpreter /system/bin/linker64, for Android 30, built by NDK r29`。所有 `LOAD` 段均按 16 KB（`0x4000`）对齐，`DT_NEEDED` 仅含 `libdl.so`、`libm.so`、`libc.so`。API 30 强符号缺失 0，宿主机路径泄漏 0。
- **eBPF** `ci/ebpf-objects.sh verify legacy-tc` 通过。`stackmap.py` 估算现代与 `compat-5x` 两套 TC 入口的调用链最大栈深为 416 B，低于 512 B 上限。
- **非沙箱宿主机单测** 以下各组均为 0 失败。
  - `honk-ebpf-common`（26）、`honk-config`（767）、`honk-dns`（95）、`honk-io`（54）、`honk-netstack`（616）和 `honk-outbound`。
  - `honk-core --bin`（5）、`honk-core --lib` 默认特性核心模块（208）及完整特性模块（1,239）。
- **OnePlus 13 实测** Android 17（API 37），Linux `7.3.11-bushi.love`，8 核。
  - `--version` 与 `-t` 校验通过，`boxctl` 正常启动核心。`/proc/$PID/maps` 显示已映射 `/apex/com.android.runtime/bin/linker64` 和 Bionic 的 `libc.so`、`libdl.so`、`libm.so`。8 个 `tokio-rt-worker` 跨 CPU 0–7 并发运行。
  - 自动识别系统时区 `+08:00`，蜂窝接口从 `rmnet_data1` 切换至 `rmnet_data5` 后自动重挂。Clash API（`9090`）和 Doona（`9527`）正常。国内直连 HTTPS 并发请求 16/16 返回 `200`，海外代理 HTTPS 并发请求 16/16 返回 `204`。`honk.log` 中 `ERROR` 为 0，部署后 `dmesg` 中 BPF 校验错误为 0。
- **补丁** `patches/honk-android.patch` 基于 `69b7d088`，涉及 273 个文件，共 43,849 行。上游正向与 CI 反向 `git apply --check` 均通过。

## v1.0.21 (2026-12-28)

### 同步上游、优化 eBPF 数据面并修复实机探测

- 同步 [daeuniverse/honk `a0d602b3..3c38c326`](https://github.com/daeuniverse/honk/compare/a0d602b3...3c38c326) 的 11 个提交。新增 Shadowsocks 多跳 UDP 链，改进 datapath 配置错误诊断，热重载可应用地理数据下载 URL 与路由。DNS 复用 TCP 流失败时改用新连接重试，并修复 Aya 两段内核版本号回退。
- 优化单队列 TUN RX 与 Direct 套接字在活跃轮次的轮询。由原生 `honk-io` 统一管理 XDP、TUN 和 bare TUN 的 I/O。通过 `Config` 限制 TUN GRO 的 `rcv_wnd`，默认 TCP 拥塞控制改为 BBR。同步 outbound 分配计数测试、CI syslog 测试和 reload benchmark 构建改进。
- 同步 [Zakkaus/doona `d3caa943..a421682f`](https://github.com/Zakkaus/doona/compare/d3caa943...a421682f) 的 12 个提交，版本仍为 `0.1.0-rc.10`。节点列表记住地区筛选，批量测试遇到单节点繁忙时继续处理其余节点，单次探测支持并发测试多个节点。减少首页加载的节点页代码，修复语言切换竞态，对重复警告去重，并更新登录页、Qiangguo 调色板和站点链接。标准版与 Lite 版均保留 Android 核心在线更新入口，标准版卡片新增 `status?.applying` 忙碌判断。
- 完成 Rust crates 与 `webui/` 的逐切片审查，精简冗余分支、重复校验、多余克隆和无用路径，并优化 `honk-io`、TUN、`honk-netstack` 与 `honk-outbound` 热路径。现代与 `compat-5x` 共用同一分片键写入函数，并消除进程名规范化的二次栈拷贝。两种路径的 TC 路由函数均无 `memset`、`memcpy` 或 `memmove` 调用，全链最大栈深 416 B（上限 512 B）。
- 修复 OnePlus 13 上 `SOCK_OPS::bpf_get_netns_cookie` 的启动探测，直接依据加载结果判断支持情况，消除启动探测产生的 BPF 校验失败日志。部署脚本仅初始化缺失目录并设置本次推送文件的属主，保留已有状态库与地理数据目录权限。
- **构建与实机验证**
  - **补丁** 基于 `3c38c326` 的 `patches/honk-android.patch` 涉及 148 个文件，共 35,878 行。正反向 `git apply --check` 与 CI 反向校验通过。
  - **Rust** `honk-io`、`honk-netstack`、`honk-ebpf-common`、`honk-config`、`honk-dns`、`honk-outbound` 和 `honk-core`（含 `native-api`）验证通过。`clash_api_test` 42/42、`native_api_test` 63/63 及 `ebpf,native-api,dns-syslog` 特性组合检查通过。
  - **WebUI** ESLint 无错误、无警告，`pnpm typecheck` 和 `notices.test.mjs`（16/16）通过。268 个测试文件共 4,686 项单测通过，标准版与 Lite 版构建通过。
  - **交叉编译** `honk-android-arm64` 为静态链接、已剥离符号的 `aarch64-unknown-linux-musl` 成品，约 49 MiB。宿主机路径脱敏检查中，用户名命中 0 次。
  - **OnePlus 13 / Android（Linux `7.3.11-bushi.love`，aarch64）** 约 620 ms 完成启动与 68 条编译路由加载，使用 `modern-freplace` 与 TCX 挂载（`compat_5x=false`）。蜂窝从 `rmnet_data2` 切换到 `rmnet_data4` 后自动重绑。Clash API `/version`、Doona `/ui/` 与 `/ui/lite/` 正常，国内直连与海外代理 HTTPS 均通过。新增 221 行运行日志中 `ERROR = 0`、`WARN = 0`。

## v1.0.20 (2026-12-24)

### 同步上游主线并修复 Android 热点回复 headroom 死锁（Closes #10）

- 同步 [daeuniverse/honk `b088f031..a0d602b3`](https://github.com/daeuniverse/honk/compare/b088f031...a0d602b3) 的 9 个提交（对应上游 `v0.1.0-beta.8`）：Native API 支持在启用监听密钥（listener secret）时进行块级配置编辑（`#652`）；修复 TUN pump 首次监听输出时的 epoll 排空（`#653`）；优化 netstack 调试计分板与 dev 性能（`#654`、`#656`）；同步 CI / XDP / UDP 探活测试改进及 Doona AGPL 许可打包（`#655`、`#657`、`#659`、`#660`、`#661`）。
- 同步 [Zakkaus/doona `589b12ede..d3caa943`](https://github.com/Zakkaus/doona/compare/589b12ede...d3caa943) 的 9 个提交，版本升级至 `0.1.0-rc.10`：支持策略组重命名、在监听密钥模式下编辑策略组/规则/DNS 上游、设备作用域选择（选择走代理的设备）及只读密钥提示优化；标准版与 Lite 版完整保留 Android 核心在线更新入口。
- **彻底修复 Android Wi-Fi 热点（`lan_interface: wlan2`）回复无法到达客户端问题（Closes #10）**：
  - **根因**：经 `daens` 透明代理并通过 `veth`（`dae0peer`，`needed_headroom = 0`）发出的 UDP/原始回复按 `LL_RESERVED_SPACE = 16` 分配，扣除 14B 以太网头后仅剩 **`2` 字节 headroom**；`dae0_ingress` 调用 `bpf_redirect(ifindex, 0)` 时内核不会按目标网卡的 `needed_headroom` 扩容。在依赖 `netdev->needed_headroom` 的 Wi-Fi SoftAP 驱动（典型为 Google Pixel 7 的 Broadcom `bcmdhd4389` 启用 `HOST_SFH_LLC`，声明 `needed_headroom = DOT11_LLC_SNAP_HDR_LEN = 8` 且 `dhd->pub.hdrlen = 0`）上，`dhd_start_xmit` 先返回 `NET_XMIT_SUCCESS`（`net_dev_xmit rc=0`、`dropped=0`）入队 flowring，随后 `dhd_prot_txdata` → `dhd_ether_to_8023_hdr` 因 `PKTHEADROOM < 8` 返回 `BCME_BUFTOOSHORT` → `BCME_NORESOURCE`，驱动将首个 2B headroom 的 DNS 回复重新插回 flowring 队头且不释放（`skb:kfree_skb = 0`），导致该客户端所在 flowring 发生队头阻塞死锁，连带后续 TCP SYN-ACK 在内的全部回复均无法下发。
  - **修复**：在 `crates/honk-ebpf/src/ingress.rs` 的 `do_tproxy_dae0_ingress` 中，对 `from_wan == 0` 的 LAN 出口重定向新增 `ensure_lan_egress_headroom`（`LAN_EGRESS_MIN_HEADROOM = 64`，跳过 `gso_segs > 1` 的 TCP GSO 帧避免标记 `SKB_GSO_DODGY`），通过 `bpf_skb_adjust_room(BPF_ADJ_ROOM_MAC, BPF_F_ADJ_ROOM_FIXED_GSO)` 执行 `+64` / `-64` 零净变更扩展，触发 `skb_cow_head` 在 headroom 不足时按 `NET_SKB_PAD` 对齐扩容并在 headroom 充足时零分配，同时完整保留 `CHECKSUM_PARTIAL`、报文字节、头部偏移及 Linux 5.4–6.18+ 兼容性。
- **实机热点与自动化验证**：
  - **OnePlus 13（`6.18.68-android17-6-4k`）真实 `wlan2` SoftAP + 电脑 `wlp1s0` 策略路由 + 本地 SOCKS5 强制代理 A/B 对照（隔离 `tracefs` 实例 kprobe 观测 `dev_hard_start_xmit`）**：
    - 基线 `v1.0.19`：30/30 `wlan2` 回复包均经 `dae0_ingress`（`pkt_type=3`），其中 **5/5 UDP DNS 回复 `headroom = 2B`（100% 触发 `< 8B` `HOST_SFH_LLC` 失败）**，TCP 回复 4/25 为 `cloned=1`；
    - 候选 `v1.0.20`：27/27 `wlan2` 回复包均经 `dae0_ingress`（`pkt_type=3`、`ip_summed=3 CHECKSUM_PARTIAL`、`cloned=0`），**4/4 UDP DNS 回复 `headroom` 稳定提升至 `66B`（`0` 包 `< 8B`，`0` 包 `< 64B`）**，**23/23 TCP 代理回复（66B–5,300B 含 GSO）保持 `246–254B` headroom 且 `0` cloned**；电脑 `wlp1s0` 端 4/4 UDP/53 DNS（网关与公网 DNS）与 3/3 经 `daens` TPROXY 代理的 HTTP/HTTPS 请求全部通过且延迟稳定。
  - **全量构建与测试**：`ci/ebpf-objects.sh verify legacy-tc` 与 `stackmap.py` 校验通过（`dae0_ingress` 现代 320B / compat 288B，全部 TC 链 ≤ 416B）；`honk-ebpf-common` / `honk-config` / `honk-dns` / `honk-outbound` / `honk-core`（含 `native_api_test`、`clash_api_test` 与 `geosite` 路由测试）全通过；Doona WebUI `typecheck` / `check:i18n` / `check:case` / `notices` 与 **268 个测试文件 / 4,724 项单元测试**全通过，标准版与 Lite 版均构建通过；`patches/honk-android.patch`（基于 `a0d602b3`，137 文件）正向与反向 `git apply --check` 均通过。

## v1.0.19 (2026-12-24)

### 同步上游并修复发布前审计问题

- 同步 [daeuniverse/honk `9bbd3fce..b088f031`](https://github.com/daeuniverse/honk/compare/9bbd3fce...b088f031) 的 9 个提交。Hysteria2 在认证时按服务端 `Hysteria-CC-RX` 协商上传速率，遵守 `auto` 和服务端上限；Brutal 对丢包的额外补偿最多 25%，ACK 延迟导致 QUIC 发送预算用尽时暂停发送，不再直接断开连接。路由表达式括号诊断定位到对应行，并同步配置示例和迁移说明。
- 新增可选固定点 BBRv3（TUN、XDP、WireGuard；默认仍为 CUBIC）。Native API `POST /api/v1/config/validate` 的 JSON 请求体上限由 64 KiB 提高到 1 MiB（其他路由上限不变）；支持通过 `DELETE /api/v1/groups/{group_id}` 删除未被引用的分组；修复 Android CI 的 BoringSSL 配置。
- 同步 [Zakkaus/doona `6e4aef1..589b12ede`](https://github.com/Zakkaus/doona/compare/6e4aef1...589b12ede) 的 89 个提交，版本 `0.1.0-rc.9`。标准版与 Lite 版保留 Android 核心更新入口；面板接入 DNS 统计和上游列表、节点链接预览、WireGuard 节点管理、配置修订命名与条件切换和界面修复。
- 标准版核心更新卡片改用上游 `rp-snippet` 样式，移除 Effect 内同步状态调用并修正模拟变量声明，使标准版和 Lite 版完整检查通过。
- 修复 Android 热点 LAN 回复的包类型设置（关联 #10）：`dae0_ingress` 对 LAN 重定向恢复 `PACKET_OTHERHOST`（此前误设为 `PACKET_BROADCAST`），宿主发起并经 WAN 注入的回复保持 `PACKET_HOST`；在 OnePlus 13 上以独立探针、临时 kprobe 以及真实 SoftAP 热点客户端（DNS/TCP/HTTP）验证修复前基线与候选均通，候选热点接管无回归。该结论仅覆盖 OnePlus 13；Pixel 7 `bcmdhd4389` 的 #10 报告仍需目标设备实测，暂不能据此关闭 Issue。
- 发布前审计修复：实例锁以 `O_NOFOLLOW|O_CLOEXEC` 和 0600 创建/打开并校验属主与文件类型；核心更新状态、能力与执行接口统一要求 `config_write && admin_authorized`；`admin_authorized()` 收紧为仅 credentialed，匿名回环不再授予 `config_write` 或 `--store db` 提升，并拒绝对配置内容、配置源/导出、节点、预览、分享链接与 provider 的匿名读取；默认配置模板与 skill 改为禁用的 `native_api` 占位 + 高熵静态 secret 指引，提醒现有 `honk.db` 活动 revision 需重新导入或重建；DNS `dial_mode: domain` 核验移除无约束的 `asis` 全缓存扫描与 `bootstrap` 回退，恢复 fail-closed（缺原始目的地址时 `Unavailable`）；compat-5x 事件环消费者仅在槽位 `seq` 匹配时推进游标（防止写者抢占/乱序造成永久丢事件），统计并告警溢出跳过，空闲/错误轮询从 50ms 退避至 250ms；核心更新卡片在刷新中止后仍复位 `applying`；Lite 版注入根包版本消除 `vundefined`；存在本地 `webui/` 时忽略 `FETCH_DOONA=1` 以免替换为缺少 Android 核心更新入口的旧上游前端；eBPF 收据输入纳入 `crates/honk-ebpf/build.rs`；Clash 1 Hz 流量采样改用无分配累计（溢出时回退原快照）；`.gitattributes` 约束 `toolchain/rustc-remap-wrapper` 使用 LF。`crates/honk-ebpf/` 与 `crates/honk-core/src/ebpf/` 内修改依上游 `CONTRIBUTING.md` §2/§6 仍需人类维护者或 §11 领域专家复审。

### 验证与升级说明

- `honk-core` 单元测试：3,402 通过 / 0 失败 / 256 忽略（需本机 `geosite.dat` 资产的 4 项路由用例在提供资产后通过）；native-api 配置/安全测试与 OnePlus 13 隔离回环 smoke（标准版与 Lite 版）通过。
- OnePlus 13（PJZ110，Android 17）真实 SoftAP 热点 A/B：基线与最终候选均绑定 `wlan2`，电脑 Wi-Fi 客户端 DNS/TCP/HTTP 及手机自测通过，候选无回归；官方 BoxProxy 已恢复且原配置校验一致。Pixel 7 的 `#10` 仍需目标设备复测，因此未关闭该 Issue。
- 按用户决定，本次跳过耗时较长的性能/功耗对照（normal / peak）并将其移出本次发布门禁；此前长窗受设备屏幕熄灭或温控状态影响均保留为 `HOLD` 记录，不作为通过依据。`crates/honk-ebpf/` 与 `crates/honk-core/src/ebpf/` 的数据面修改仍需人类维护者/领域专家复审。
- **升级前请备份**：`allow_anonymous_loopback: true` 与 `config_write: true` 同时启用现在会在校验阶段被拒绝；若现有配置使用该组合，请先备份并在 `native_api` 中生成高熵静态 `secret` 后重新导入活动配置（或按 troubleshooting 指引重建 `honk.db`）。

## v1.0.18 (2026-12-21)

### 同步 honk 主线，保留 Android 与官方 BoxProxy 适配

- 合入 [daeuniverse/honk `7b124ba0..9bbd3fce`](https://github.com/daeuniverse/honk/compare/7b124ba0...9bbd3fce) 的 10 个提交。Doona 主线仍为 `6e4aef1`，保留标准版和 Lite 版的核心更新入口。
- 直连 UDP DNS 在路由失效时停止分配新查询到旧套接字，不中断已发出的查询。保留 Android 切网时对接收端断链的处理，以及为备用 DNS 预留的超时时间。
- NFQUEUE 使用上游单次写锁激活与批量回收。分享链接中的证书指纹格式错误时，在解析阶段跳过该节点并告警，不会忽略指纹继续连接。
- 同步 Score 嵌套分组和链路故障判断、TUN 批处理、XDP 连接跟踪修复，以及 Native API 的 DNS 统计、上游列表、修订激活和连接计数。订阅与地理数据下载支持在原大小限制内解压 gzip 和 Brotli。
- 修复 BoxProxy 配置省略 `global.data_dir` 时在线保存被误拒绝的问题。配置兼容性报告不再把正在使用的 `fallback_resolver` 标为未生效。
- **升级前请备份**：状态库由 v4 升为 v5。停止服务后，备份原核心及整个 `honk/data/state/` 目录。回退到 `v1.0.17` 时须停服并成对恢复，不能只换回旧二进制。备份含私密配置，请仅在设备私有目录保存。

## v1.0.17 (2026-12-19)

### 新增 Linux 5.4 / 5.10 `compat-5x` 双对象 eBPF 适配（全系支持扩展至 Linux 5.4+）与修复 `#9` 连接归属丢失
- **Linux 5.4 / 5.10 / 5.15+ `compat-5x` 双对象 eBPF 架构（`0801789`）**：
  - 在内置现代 `honk-ebpf`（Linux 6.1+ / 6.6+ / 6.18+，零回归）基础上新增 `honk-ebpf-compat` 兼容对象，运行时按内核能力（`kernel_btf`、`SOCKMAP`、`SO_NETNS_COOKIE`、`freplace`、`RINGBUF` 等）自动切换，将 Android 支持下限由 GKI 6.1 拓展至 **Linux 5.4+**；
  - 数据面采用 10 阶段 `COMPAT_STAGE_PROGS` 尾调用管线 + 独立 `SCHED_CLS` 编译型尾调用路由（`ROUTING_PROG_ARRAY`）、`daens` 内 IPv4/IPv6 `xt_TPROXY`（TCP+UDP）分发、无 `RINGBUF` 的 `COMPAT_EVENT_RING` 事件环、`SO_NETNS_COOKIE` netns inode 回退、`SO_RCVMARK` compat UDP/53 路径与 Netlink `clsact` 挂载；
  - `compat-5x` 启用纯 **TGID 绕过**（控制面套接字在用户态写入 `SOCKET_IDENTITY` `BPF_MAP_TYPE_SK_STORAGE`，eBPF 侧按 `control_plane_pid` O(1) 放行，暂不依赖 `SO_MARK` / `sk_mark`）；Linux `< 5.7` 自动以 `CgroupAttachMode::AllowMultiple` 与 Android `netd` 共存并在 5.4 上优雅降级进程名捕获（保留 `honk_tcp_passive`），5.10+ 上 5 个 `tproxy_wan_cg_*_comm` 进程名钩子全量生效。
- **修复 Linux 5.10 ARM64 编译型路由 `BPF_PROG_LOAD` 返回 `ENOTSUPP (524)`（`45652c7`）**：
  - 针对 Linux `< 6.1` ARM64 JIT（缺少上游 `19f68ed6dc` `kvcalloc` 修复）在指令数 `>= 8,192` 时 `kcalloc` 申请 `order:4`（64 KiB）连续物理页失败并触发 `CONFIG_BPF_JIT_ALWAYS_ON` 返回 `-ENOTSUPP (-524)` 的根因：
    - 将 `compat-5x` 进程名规则展开上限收紧至 `TASK_COMM_LEN`（16 字节，与 `normalize_process_name_compat` 对齐），66 条规则总指令由 `11,151` 降至 `4,550`；
    - 在 `routing_matcher/codegen.rs` 与 `ebpf/real/routing.rs` 实现 `1..=24` 片尾调用路由链（每代独立私有 `PROG_ARRAY` + 136 字节 `PERCPU_ARRAY` 传递位图与 `READY` 掩码，默认每片上限 `3,500` 条指令，遇 `ENOTSUPP(524)` 自动退避至 `960` 条指令 / `order:0` 单页），并对 `log_level=2` `ENOSPC(28)` 自动降级为 `log_level=1` 保留 verifier 诊断结论。
- **修复 `/api/v1/connections` 与 Clash API `/connections` 部分连接 `chain=[]`、`rule_expression=null`、`chain_source`/`rule_source=unknown`（Closes #9，`fef705d`）**：
  - 在连接准入阶段于 `ConnectionOwner` 冻结 `NativeAttribution`（覆盖 TCP、UDP 与 DNS 控制面连接），并为内核直通/路由连接补充无锁 `cached_domain_bitmap` 规则归属补算，避免已确定 `outbound` 的连接在 Doona / zashboard 面板丢失规则与链路列。
- **实机与自动化验证**：
  - **Linux 5.4.254（Android）**：`compat-5x` 全流程启动、TGID 绕行、TPROXY TCP/UDP、DNS、Native/Clash API 实机验证通过；
  - **Linux 5.10.136（Android 12 ARM64）**：实机两轮启停全绿，66 条规则编译为 2 片尾调用路由（`3,490 + 1,060 = 4,550` insns，30–32ms 一次加载），5 个 `*_comm` cgroup 钩子、`honk_tcp_passive`、`daens` IPv4/IPv6 `xt_TPROXY`、UDP/53 透明链路与优雅卸载/重启恢复全部验证通过；
  - 补齐 `compat-5x` 多分片迷你 eBPF VM 等价性测试与 `#9` TCP/UDP 归属冻结回归测试，同步更新 [`patches/honk-android.patch`](./patches/honk-android.patch) 并通过双向校验。

## v1.0.16 (2026-12-18)

### Android 切网稳定性修复与待机功耗深度治理（待机 CPU -83.6%）
- **修复 Wi-Fi ↔ 5G 切网后代理会话与 DoH 僵死**：
  - `build.sh` 启用 `socket-protect` 特性以激活 `NetworkEpoch`；`ControlCommand::NetworkChanged` 联动 `invalidate_network_state()` 与 `connection_pool.clear()`，并将代理 DoH 建连超时下限提升至 `6s`，消除切回 Wi-Fi 时的 3s TLS 超时、节点误标 dead 与 FD 滞留。
  - 修复 `UdpPool` 遗漏 `ECONNRESET(104)` 等 Android `netd` `SOCK_DESTROY` 错误码导致 `bootstrap_udp` 主分片长期卡死及 `receive_loop` 空转风险，并允许及时回收已停止的 `shards[0]`。
- **大幅降低息屏待机 CPU 与内核 `stime` 唤醒开销**：
  - 缓存 `native_api/telemetry.rs` cgroup 路径与 eBPF `memlock`（30s 刷新），消除 1 Hz 全量 `/proc/self/fdinfo/*` 与双次 256 KB `/proc/self/mountinfo` 扫描；无客户端且无流量时 `sample_traffic` 降频至 5s；
  - `run_tcp_admission_scaler` 迁至 `spawn_blocking` 且空闲跳过 `/proc/self/fd` 枚举；`PacketSnifferPool`（原 4 Hz）、`SubscriptionSupervisor`（原 1 Hz）与 Clash API `/traffic`、`/memory` 采样器实现空闲挂起/无订阅退出；
  - 恢复 Android 默认 `RecorderMode::Auto`（保留 `HONK_RECORD_ALWAYS` 显式开关）；DoH H2 空闲 90s 自动关闭、Selector 预热 60s 无流量降频、alive 恢复检测 60s 下限、SQLite 延迟写入脏检查、BPF janitor 自适应退避 `2s..10s`、netlink 兜底对账 300s、Android 默认 4 Tokio worker 线程。
- **Linux 6.18 适配收敛**：仅 LAN 模式开启 `net.ipv6.conf.all.forwarding=1`、cgroup 升级收窄至实际挂载的 6 类 hook、`detach_hooks()` 幂等化。
- **实机验证**（OnePlus 13 / `6.18.68-android17-6-4k` + `memcomp`）：`honk-core` 108/108 + `honk-outbound` 90/90 单测全过；两轮 Wi-Fi ↔ 5G 切换 16/16 请求全通；息屏待机 CPU 由 `881.0 ms/min`（1.468% 单核）降至 `144.1 ms/min`（0.240% 单核，**-83.6%**），小核 384 MHz 驻留由 `77.11%` 升至 `88.16%`；同步更新 [`patches/honk-android.patch`](./patches/honk-android.patch) 并通过 CI 反向校验。

## v1.0.15 (2026-12-17)

### 兼容官方 BoxProxy `startup-config.dae` 包装层，彻底恢复 Doona 全部 10 项管理功能
- **修复官方原版 BoxProxy（`com.boxproxy.box` `v371` / `v386`）下 Doona 面板显示「10 项功能未开启」的问题**：
  - 官方 `boxctl` 每次启动都会将 `<box>/honk/<config>.dae` 复制为 `<box>/run/state/config/startup-config.dae`，并在末尾无条件追加 `experimental { native_api { config_write: false } }` 同时传参 `--store file`，覆盖掉用户源配置中的 `config_write: true`；
  - 在 `crates/honk-core/src/lib.rs` 新增 `resolve_boxproxy_source_config` 与 `maybe_upgrade_android_store`（含回归测试 `boxproxy_startup_config_promotes_to_db_when_user_config_allows_writes`）：仅当 Android 运行时以 BoxProxy 注入的 `startup-config.dae` 包装层启动、与 `<data_dir>/../<name>.dae` 前缀完全一致，且用户源配置显式启用 `config_write: true`、通过管理授权且 `data_dir` 与 `--data-dir` 一致（或保持默认 `/var/lib/honk`）时，自动还原真实源配置路径并升级至 `--store db`；
  - 若用户主动设置 `config_write: false`、显式配置了不匹配的 `data_dir` 或启用了 BoxProxy 配置改写，则安全保持只读 `--store file` 模式零干扰；同步修复非默认 `--data-dir` 被旧版 `peek.global.data_dir` 覆盖的缺陷。
- **验证**：已在 OnePlus 13（Android 17 / GKI `6.6.118` + 官方 `com.boxproxy.box`）实机验证通过：`/api/v1/capabilities` 显示 `store: "db"`、`config.writable: true`、`config.create: true`，以及 `nodes` / `providers` / `groups` / `geodata` / `config_import` / `config_revision` / `provider_edit` / `runtime_mode` 全部恢复开启，`health: "healthy"`、`degradations: []`、国内直连 `0.16s` / 海外代理 `0.33s`；同步更新 [`patches/honk-android.patch`](./patches/honk-android.patch)（88 文件、9,847 行）并通过反向校验。

## v1.0.14 (2026-12-17)

### 合并上游 `daeuniverse/honk`（`7b124ba0`）与 `Zakkaus/doona`（`6e4aef1`）
- **合并上游 `daeuniverse/honk` 主线 `8b0687bc..7b124ba0`（29 个提交）**：
  - 完整合入 `#483` sans-io netstack、XDP/TUN 架构与 `honk-dns`/`honk-matcher`/`honk-io`/`honk-datapath`/`honk-netstack`/`honk-xsk` 分拆，接入原生 `/api/v1/x-honk/runtime/mode`、`config_revision`、`node_share_link`、`provider_edit`、`runtime_usage` 接口及 `ci/ebpf-objects.sh` 多对象 eBPF 构建（`honk-ebpf` / `honk-host` / `honk-tun`）；
  - 完整保留全部 Android GKI 6.1+ / 6.6+ eBPF 数据面适配（`BTF_FUNC_GLOBAL` 校验器优化、高通蜂窝 `sk->sk_mark` 旁路、直连 `TC_ACT_UNSPEC`、WAN/LAN 原生 `direct(must)` UDP 过期续传、ARM64 `kprobe` UDP 追踪、Netlink `clsact`/BTF 回退与根 cgroup 自动升级）、独立 cgroup 内存遥测、核心在线更新（`/api/v1/x-honk/core/update`）与 DNS 韧性补丁，清理早期废弃的 `--host-tproxy` 选项。
- **合并上游 `Zakkaus/doona` 内嵌前端主线 `2e43b66..6e4aef1`（24 个提交）**：
  - 接入上游 `#731` 原生 `/api/v1/x-honk/runtime/mode` 出站模式切换、`#734` 新版总览/小组件布局与 `#733` 大小写路径规范化，移除旧版改写配置文件的模式补丁，完整保留标准版与 Lite 版「核心更新」面板。

### 取消自定义 Rust 重构版 BoxProxy 并全面回归官方原版 BoxProxy（Closes #6, #7）
- 官方原版 **BoxProxy（`com.boxproxy.box`，`>= 26.12.14.dfd5404` / `v386`，官方链接：<https://t.me/zero_o0/341>）** 已原生内置支持 `honk` 核心、`ebpf` 模式、Doona WebUI 及 `Wcoom/honk-android` 核心更新源。
- 移除本仓库自维护的 `boxproxy/` 纯 Rust 工作区、`build-boxctl.sh`、`build-boxproxy-apk.sh` 与 `patches/boxctl-honk.patch`（同步彻底消除自定义 `boxctl`/`boxbpf-rs` 引发的 `#6`、`#7` 问题），将 `config/config.example.dae`、`.github/workflows/ci.yml`、`skill/honk-android/` 及全部文档路径统一迁移至官方 `com.boxproxy.box`（`/data/user/0/com.boxproxy.box/files/box` 与 `/data/adb/service.d/boxproxy-box.sh`）。

### 前瞻修复 6 项上游 `daeuniverse/honk` 未决 Issues（含回归测试）
- **`#569`**：修复 `control/reload/transaction.rs` 在 `install_health`（`sync_group_check_urls`）之后才调用 `invalidate_group_health_observations()` 导致热重载后 `HealthHistory` 观测纪元永久为 `None`、探活结果不再更新的缺陷。
- **`#583` / `#606`**：修复 `dns/transport/udp_pool.rs` 在 PPPoE 重拨或手机 Wi-Fi↔5G 切网触发 `ENETUNREACH`/`EADDRNOTAVAIL`/`ENETDOWN` 时未停止旧 socket 导致直连 UDP DNS 永久卡死的缺陷，并修复 `send()` 失败及 `Retirement::Abandoned` 错误刷新 `last_activity` 的问题（保留 `EMSGSIZE` 不误杀健康 socket）。
- **`#605`**：修复 `native_api/offline.rs` 离线准入未对跨订阅重复节点去重导致多订阅包含相同节点时地理数据更新报 `dependency_validation_failed` 的缺陷，并在 `geodata.rs` 记录具体诊断原因。
- **`#596`**：修复 `control/nfqueue/{cell,commit,transition,watchdog}.rs` 中 `ArmDirect` 后复用预武装 `started_at + HARD_HOLD_TIMEOUT` 截止线以及 `expire_commit` 在看门狗/取消竞态中误调用 `fail_armed` 引发 `DirectArmed flow lost its initializer before activation` 致命退出的缺陷。
- **`#617`**：修复 `lib.rs`、`control/reload/transaction.rs`、`subscription.rs` 中单个节点 TLS 预检失败（如非法 `pinSHA256`）导致整个节点集或订阅被整批拒绝的缺陷，改为 fail-closed 丢弃单个异常节点并输出含节点名与原因的告警。
- **`#611`**：将 `control/dns_control.rs` 的 `SERVFAIL` WARN 日志改为 `{error:#}` 输出完整错误原因链，配合 `dns/transport/doh.rs` 的 25s/5s HTTP/2 PING 保活主动淘汰陈旧代理 H2 会话。

### 审核并引入下游社区优化与完善贡献者名单
- **引入自 [`reigadegr/honk-android`](https://github.com/reigadegr/honk-android)（`@reigadegr`）**：
  - `--store db` 启动时若配置未显式声明 `global.data_dir`（仍为默认 `/var/lib/honk`），自动对齐采用 `--data-dir` 并同步修正首次导入比对逻辑，修复极简配置搭配 `-d <dir> --store db` 直接退出的问题（显式指定不同目录仍拒绝）；
  - 为 `toolchain/aarch64-linux-musl-{gcc,g++}` 与 `build.sh` 补齐 `-ffile-prefix-map`（`$SOURCE_ROOT -> /src`、`$HOME -> /build`），彻底消除 BoringSSL / aws-lc / libsqlite3 / jemalloc 等 C/C++ 依赖带入成品二进制的宿主机绝对路径；
  - 为 `.github/workflows/ci.yml` 增加 `workflow_dispatch` 手动触发支持，并在 `.gitattributes` 补齐 `toolchain/` 包装器 LF 约束。
- **引入自 [`zhongluo3543-job/honk-android`](https://github.com/zhongluo3543-job/honk-android)（`@zhongluo3543`）**：
  - `honk-config` 与 `ebpf/interface.rs` / `interface_state.rs` 支持 IPv4/IPv6 双栈独立默认路由探测，`auto` 同时绑定不同接口的 IPv4/IPv6 WAN 路由与对应 sysctl（并同步合并 `plan.bound` 派生索引确保状态追踪完整）；
  - `ebpf/real/iface_watch.rs` 将 `has_link_message` 扩展为 `has_network_message`，在收到地址（`20/21`）、路由（`24/25`）和策略规则（`32/33`）netlink 事件时同样立即触发 eBPF 接管核验；
  - `native_api/dns/cache.rs` 修复 `coverage.persistent` 硬编码 `false` 的问题，改为动态上报 `state.dns.persistence().is_some()`；
  - `config/config.example.dae` 扩展 WebRTC STUN/TURN 规则，分别精确覆盖 UDP `3478-3481, 5349-5350, 10000, 19302-19309` 与 TCP `3478-3479, 5349-5350`。
- **引入自 [`xuanmojinxue/KiteCore`](https://github.com/xuanmojinxue/KiteCore)（`@xuanmojinxue`）**：
  - `auto` 模式在 `getifaddrs` 与拓扑解析阶段过滤 `DOWN`（非 `IFF_UP`）网卡，`fib_trie` 回退扫描全部 Android netd 策略表并优先选择 `UP+RUNNING` 网卡、次选 `UP` 网卡，绝不选入 `DOWN`/`lo`/`dummy0`/`dae*`；
  - `control/lifecycle/tc.rs` 将 `warn_lan_self_protection` 自保护校验收窄至实际绑定的 `lan_roots` 接口地址，消除热点模式下因蜂窝 WAN IP 触发的误报警告。
- **已关闭 Issues 全量复审与贡献者致谢**：
  - 逐一复审 `Wcoom/honk-android` 全部已关闭 Issues（`#1`–`#4`、`#6`–`#8`），确认合并 `7b124ba0` 后全部修复零回归；
  - 在 [`README.md`](./README.md) 新增 **安全漏洞披露** 指引与 **贡献者（Contributors）** 名单，致谢仓库提交者、Issues 反馈者（`@isou142`、`@cty109163`、`@acker91`、`@yu06816`、`@jingde-air`）及下游优化贡献者（`@reigadegr`、`@zhongluo3543`、`@xuanmojinxue`）。

### 构建与验证（宿主机全量校验；本次无连接 ADB 真机）
- **eBPF 多对象构建与栈深校验**：`sh src/ci/ebpf-objects.sh verify legacy-tc` 通过（`honk-ebpf` 3.0 MB、`honk-host` 27 KB < 32 KB、`honk-tun` 667 KB，均含 `.BTF` 与 `.receipt`）；`stackmap.py` 确认全部 TC 调用链栈深 ≤ 416B（`wan_egress_{l3,l2}` 416B、`lan_ingress_{l2,l3}` 352B、`wan_ingress_l3` 288B）。
- **Rust 测试全通过**：`honk-config`（**307/307**，含双栈 IPv6 与 `fib_trie` 多表解析新增单测）、`honk-core`（`--features ebpf,native-api,clash-api,rprx` 针对全部改动模块 **82/82**，1 项需 root 忽略；上游合入回归套件 **175/175**）、`honk-dns`（**44/44**）、`honk-ebpf-common`（**26/26**）、`honk-outbound`（**1,453/1,453**，2 ignored）全部通过，0 失败。
- **Doona WebUI 全通过**：标准版与 Lite 版 `pnpm build`、`pnpm typecheck`、`pnpm check:i18n`、`pnpm check:case` 与 **253 个测试文件 / 4,509 项单元测试** 全部通过。
- **ARM64 静态产物、路径脱敏与补丁**：`./build.sh` 成功编译 `honk-core`（44,313,232 字节，static stripped `aarch64` ELF，内嵌多对象 eBPF 与 Doona 标准版/Lite 版前端）；`toolchain/aarch64-linux-musl-{gcc,g++}` 的 `-ffile-prefix-map`（`$SOURCE_ROOT -> /src`、`$HOME -> /build`）已通过独立编译校验确认对 `.c`/`.cc` 目标文件零宿主机路径泄漏；基于 `7b124ba0` 重新生成 [`patches/honk-android.patch`](./patches/honk-android.patch)（87 个文件、9,649 行纯文本补丁），正向与反向 `git apply --check` 均通过。

## v1.0.13 (2026-12-03)

### 修复 LAN UDP 强制直连过期丢包、非 Android 兼容性与仓库/CI 全量基线（Closes #4）
- **LAN UDP `direct(must)` / 原生直连过期续传（`crates/honk-ebpf`）**：
  - 在 `ConnLifecycle` 中将判断扩展为 `is_native_direct`（同时覆盖 `ROUTING_META_FLAG_OFFLOAD` 与 `OUTBOUND_DIRECT && must != 0`），新增 `contrack::udp::is_expired_native_direct_udp()` 并在 `ingress.rs`（`lan_ingress_udp_pre` / `do_tproxy_lan_ingress_udp_route`）、`egress.rs`、`contrack.rs` 与 `reverse_udp_available()` 中统一复用；
  - 对非退役中、无用户态代理/暂存状态的已过期原生直连 UDP（IPv4/IPv6）条目，跳过本地 socket 探测并按现行策略重评：仍命中原生直连则直接放行，若策略变更或处于退役围栏则保持 fail-closed。
- **eBPF 未定义行为、非 Android cgroup 冲突与冻结根表错误链修复**：
  - 修复 `crates/honk-ebpf/src/route.rs` `honk_normalize_process_name()` 在清零前调用 `MaybeUninit::uninit().assume_init()` 的 Rust UB 与 `invalid_value` 警告（改为先 `zero_in_place_volatile(state.as_mut_ptr())` 再 `assume_init()`；全链栈深保持 `wan_egress 416B` / `lan_ingress 352B` / `wan_ingress 288B`、零 `memset`/`memcpy`）；
  - `crates/honk-core/src/ebpf/real/attach.rs` 新增 `is_android_runtime()`，将 Android legacy cgroup hook 迁移严格限定在 Android 运行时执行，避免标准 Linux 上绕过其他程序独占的 `sock_ops` 等 cgroup 钩子；
  - `crates/honk-core/src/ebpf/real/routing.rs` 仅在 `used_btf` 返回 `EINVAL` 时回退无 BTF 描述符，并通过 `anyhow::Error::new(fallback_err).context(...)` 透传原始 `aya::maps::MapError`（如冻结路由根表时的 `EPERM`）。
- **配置模板升级为内核原生 `direct(must)` 直连**：
  - 更新 [`config/config.example.dae`](./config/config.example.dae)，将国内直连域名、大陆 App 与国内 GeoIP 全面升级为 `&& !dport(53) -> direct(must)`（走 eBPF 内核原生直连、零用户态转发开销，同时保留透明 DNS 接管），并将 `dport(853) -> DNS连接` 置于国内 GeoIP 之前避免 Android 私人 DNS 穿透；同步纳入抖音/字节系 CDN UDP DNS 解析优化。
- **测试、补丁与根级 GitHub Actions CI 全绿**：
  - 对齐 5 项 WAN 测试的原生直通预期为 `TC_ACT_UNSPEC`，修正 `honk-ebpf-common` NFQUEUE 标记测试对 `DNS_DIRECT_MARK_KIND` 与裸 `DAE_BYPASS_MARK` 的校验，`webui/tools/notices.test.mjs` 归一化 CRLF；
  - 新增根级 `.gitattributes` 强制脚本/补丁/`NOTICE` 使用 LF；重新生成并通过正/反向校验 [`patches/honk-android.patch`](./patches/honk-android.patch) 与 [`patches/boxctl-honk.patch`](./patches/boxctl-honk.patch)；新增根级 [`.github/workflows/ci.yml`](./.github/workflows/ci.yml)（4/4 任务全绿通过）。

## v1.0.12 (2026-12-03)

### 修复高通蜂窝 eBPF 旁路、直连 DNS / SNI 核验可靠性与 Android 切网缺陷
- **高通蜂窝数据面旁路与直连零误杀修复（`crates/honk-ebpf`）**：
  - **免疫高通 `qcom_qos_reset_POSTROUTING` 抹标**：新增 `bpf_sock_is_honk_bypass(sk)` 校验源 socket `sk->sk_mark` 并在 `do_tproxy_wan_egress` 入口前置结合 `control_plane_pid` 放行 `honk` 自身出站 TCP/UDP，消除高通蜂窝口 `SO_MARK` 击穿引发的自身 UDP 误杀与 TCP 端口复用自劫持死锁；
  - **阻断 `wan_ingress` 反向污染 `CONN_STATE_MAP`**：在 `do_tproxy_wan_ingress` 新增 `wan_ingress_udp_is_honk_socket()`（`#[inline(never)]`，`BPF_F_CURRENT_NETNS`），过滤 `honk` 自身出站 UDP 套接字，阻止反向学习导致 120s 过期后双向 `TC_ACT_SHOT`；
  - **保留高通 QoS 标记与下游 TCX 钩子**：`do_tproxy_wan_egress_tcp` 与 `fast_path_decision` 对 `OUTBOUND_DIRECT && mark == 0 && (!dns || must)` 移除 `ctx.set_mark(0)` 并改返 `TC_ACT_UNSPEC`，不再抹除 `qcom_qos_filter_POSTROUTING` 标记或短路下游 TC 链；
  - **消除 `direct(must)` UDP 120s–180s 丢包窗口**：在 `ConnLifecycle` 暴露 `is_offload`，并在 `egress.rs` 与 `reverse_udp_available()` 中对无代理状态的已过期 `ROUTING_META_FLAG_OFFLOAD` UDP 条目直接放行（代理/切换中流仍维持 fail-closed），消除空闲 120s 后长达 60s 的丢包卡顿。
- **直连 SNI 核验、DNS 重传与 DoH / Bootstrap 韧性加固（`crates/honk-core`、`crates/honk-outbound`）**：
  - 早期曾通过 `lookup_asis_ips` 跨源扫描 `asis` 正缓存并回退 `bootstrap` 缓解 `0ms SERVFAIL` 核验风暴；该路径绕过路由策略与来源约束且违反 fail-closed 契约，已在后续安全修复中移除（仅保留严格 `verification_answers`，缺失原始目的地址时返回 `Unavailable`）；
  - **`query_asis_udp()` 阶梯重传**：新增 `400ms` / `1200ms` 自动重传（受 `query_timeout` 约束），消除运营商 DNS 单包丢包导致的 2000ms 硬卡顿；
  - **DoH HTTP/2 PING 心跳保活**：为 `DohClient::spawn_h2()` 启用 `25s` 间隔 / `5s` 超时 PING 保活，主动淘汰蜂窝 CGNAT 静默半开连接；
  - **Bootstrap `fallback_resolver` 预算防饥饿**：`resolve_records_with_admission()` 在有界 deadline（`>600ms`）下为 `fallback_resolver` 预留约 `40%` 时间预算，修复 2s–3s 超时下备选解析器 100% 饥饿的问题。
- **Android 默认网口探测与规则热切换修复（`crates/honk-config`、`crates/honk-core`）**：
  - `wan_interface: auto` 与拓扑探测改为优先通过 UDP `connect()` 让内核按 Android `ip rule 31000` 直接求值当前激活默认网口，仅探测失败时回退扫描 `fib_trie`；
  - `iface_watch.rs` 的 `RTMGRP_NETWORK_MASK` 补齐 `RTMGRP_IPV4_RULE (0x80)` 与 `RTMGRP_IPV6_RULE (0x40000)`，即时响应 Wi-Fi / 5G 蜂窝默认网络切换。
- **验证与补丁**：新增 2 项回归测试（156 项核心单测全通过），`wan_egress` 栈深保持 `416B`、`wan_ingress` `288B`（路由路径 `memset`/`memcpy` 仍为 `0`），重新生成并校验 [`patches/honk-android.patch`](./patches/honk-android.patch)，已在 OnePlus 13（Android 17 / GKI `6.6.118`）完成蜂窝/Wi-Fi 与抖音直连实机验证（`health=healthy`、`BPF_STATS_MAP` 全 9 项错误计数 `0`、`0ms SERVFAIL = 0`、`honk` UDP 污染 `0`）。

### 合入 BoxProxy Honk 前后端分离纯 Rust 托管后端架构（零 UI 改动，撤销外置独立守护）
- **保留 100% 原生前端 UI 与 `com.boxproxy.honk` 共存边界**：基于 BoxProxy Honk `v274`（`26.11.30.925e14a`）保持 Jetpack Compose / Miuix KMP / Material 3 / Vico / Sora / 快捷磁贴 / 常驻通知服务、`resources.arsc`、`AndroidManifest.xml`、Intent 动作及 `/data/adb/service.d/boxproxy-honk.sh` 逐字节不变。
- **彻底撤销外置独立守护与 JNI 回退**：移除 `--write-backend-json`、`backend.json` 外部发现/挂载、`assets/boxctl/arm64-v8a/boxproxyd` 与 `boxproxy-jni`，仅保留单一应用托管子进程 `<nativeLibraryDir>/libboxproxyd.so --home <home> --listen 127.0.0.1:0 --mode embedded-daemon --print-ready`（4KB 页对齐、Android 10–17 W^X `apk_data_file` 合规、内存 `BOXPROXYD_READY` 48 位 CSPRNG Token 握手、断线自动重拉）。
- **`boxproxy/` 升级为四 Crate 纯 Rust 工作区**：
  - `boxbpf-rs`：纯 Rust `xt_bpf` socket-filter 汇编/加载/固定器（替代 C 版 `boxbpf`）；
  - `boxctl`：在保留 `v1.0.11` 全部 `honk` / `network-match` / `monitor` 能力基础上，导出库接口 `lib.rs`、补齐 `meow` 核心配置同步与 `clashapi_history` 6 表 SQLite 统计；
  - `boxproxy-backend`：Axum `/api/v1/*` 控制面、Clash API HTTP+WS 透明反代（增强 `.dae` `clash_api` 块作用域解析）、5 秒增量采样器 + `clashapi-history.sock` Unix 推送流，以及配置/规则集/路由匹配/连接过滤/订阅解析/沙盒文件与日志检索/流式 ZIP 备份恢复；
  - `boxproxyd` + `frontend-sdk` (`classes2.dex`) + `boxproxy/scripts/patch-boxproxy-honk.py` + `build-boxproxy-apk.sh`：通过 9 处非 UI Smali 窄口完成端到端接管与同证书发行版签名（`SHA-256 1e08a903...`，支持 `adb install -r` 免卸载覆盖更新）。
- **验证**：`boxproxy` 工作区 56/56 单元测试/集成测试通过、`cargo clippy --workspace --all-targets -- -D warnings` 零警告，已在 OnePlus 13（Android 17）完成 `adb install -r` 免卸载覆盖更新与全链路实机验证。

## v1.0.11 (2026-12-01)

### 路线回归与版本撤回声明
- 已删除并撤回实验性全量纯 Rust 重构阶段发布的 `v1.1.0`、`v1.2.0`、`v1.2.1` 版本与分支，主线回归 `v1.0.10`（`e58099d`）成熟基线持续迭代：**纯 Rust 在有些改动中带来的效果不亚于大运拉一颗鸡蛋**——内核 eBPF 数据面、`honk-core` 与 `boxctl` 继续发挥 Rust 在系统层的性能与可靠性优势，而 Android 客户端与 Web 控制面板保持各自最契合的原生技术栈。

### 合并上游 `daeuniverse/honk` 主线至 `8b0687bc`
- **合并上游 `467cfa77..8b0687bc` 共 6 个提交**：
  - **VMess UoT v2 与 IPv6 WebSocket 修复（`#565`）**：新增 VMess UDP-over-TCP v2 协议支持并修复 IPv6 WebSocket 拨号与地址处理；
  - **TUIC / Juicity 支持 QUIC `disable-mtu-discovery`（`#567`）**：打通配置解析、订阅转换与 QUIC 传输层的路径 MTU 探测禁用选项；
  - **ECH 全链路加固（`#568`）**：完善 ECH 配置校验、HTTPS 记录自动发现、GREASE 支持以及 Clash / sing-box 订阅导入；
  - **Hysteria2 UDP 热路径与 Salamander / GSO 优化（`#571`）**：深度优化 Hysteria2 UDP 转发热路径、Salamander 混淆加解密及套接字 GSO / `recvmmsg` 收发吞吐；
  - 同步上游仓库维护与 CI 更新（`#564`、`#574`），基于 `8b0687bc` 重新生成并校验 [`patches/honk-android.patch`](./patches/honk-android.patch)（正/反向 `git apply --check` 通过）。

### 合并上游 `Zakkaus/doona` 内嵌 WebUI 主线至 `2e43b66`（`0.1.0-rc.8`）
- **合并上游 `0ed10b6..2e43b66` 共 4 个提交**：同步上游 `0.1.0-rc.8` 版本发布更新（`#708`–`#710`）及策略组健康指示灯固定状态显示修复（`#712`），完整保留「节点策略选择」中枢联动、Android 独立 cgroup 8 项内存遥测与双端核心在线更新能力。

### 升级共存客户端至手机端新版 BoxProxy `v274` (`26.11.30.925e14a`)
- **提取并适配官方 BoxProxy `v274` (`26.11.30.925e14a`)**：完整移植独立共存包名 **`com.boxproxy.honk`**（桌面名称 `BoxProxy Honk` / 磁贴 `Box Honk`），支持在 `v1.0.10` 基础上免卸载直接覆盖升级并与官方原版 `com.boxproxy.box` (`v274`) 并存运行，完整保留 `Honk` 核心 `eBPF` 锁定、`.dae` 配置、Clash API 面板、首页直连内嵌 Doona WebUI、独立开机自启脚本 `/data/adb/service.d/boxproxy-honk.sh` 与内置 `Honk` 核心更新源。
- **`boxctl` 同步适配 `v274` 接口与数据库结构**：主命令支持 `network-match apply`（兼容 `wifi apply` 别名）与 `monitor {stop,restart,status}`，数据库层支持 `network_match_*`、`shared_network_*` 与 `cnip_settings` 扩展字段（自动向下兼容旧表），重新生成并校验 [`patches/boxctl-honk.patch`](./patches/boxctl-honk.patch)。

## v1.0.10 (2026-11-27)

### 合并上游 `daeuniverse/honk` 主线至 `467cfa77`
- **合并上游 `2a23ce87..467cfa77` 共 2 个提交**：
  - **Bootstrap DNS 加固与上游地址缓存（`#550`）**：为节点与 DNS 上游解析新增地址 TTL 缓存、按地址族（IPv4/IPv6/prefer_v6）分离完成窗口、固定绝对时序阶梯重传（`400ms` / `1200ms`）与并发配额截止保护，并完整保留 Android `GLOBAL_FALLBACK` 主/备直连兜底；
  - **Clash `/proxies` 上报节点存活状态（`#545`）**：节点详情补齐实时 `alive` 状态字段。
- 完整保留 `v1.0.7` 的 GKI 6.1/6.6 eBPF `BTF_FUNC_GLOBAL` 校验器修复，并基于 `467cfa77` 重新生成与校验 [`patches/honk-android.patch`](./patches/honk-android.patch)（`git apply --check` 通过）。

### Doona 内置面板：「全局出站」升级为「节点策略选择」
- **保留「出站模式」为「规则 / 直连 / 全局」三态，并将第二张卡片升级为「节点策略选择」**：
  - 在 **规则模式**（及直连模式）下，选择策略组（例如 **`自建 CDN 优选`** 或 **`智能策略 / ALL`**）并点击「应用」时，自动定位并切换代理中枢策略组（如 `总模式`）的活动策略（扁平配置则切换 `routing.fallback`），在保持「出站模式 = 规则」继续执行域名/GeoIP/App 精细分流的同时，将代理流量限定在所选策略组范围内；
  - 在 **全局模式** 下，切换策略仍即时写入 `l4proto(tcp, udp) -> <target>` 并同步中枢策略组，后续切回规则模式状态无缝衔接；
  - 节点策略卡片独立按策略组 `can_select` 权限决定是否可写，点击「应用」直接生效，补齐简/繁/英三语翻译及 `policyTarget` / `outboundMode` / `ModeSwitch` / E2E 测试。

## v1.0.9 (2026-11-27)

### 合并上游 `daeuniverse/honk` 主线至 `2a23ce87`
- **合并上游 `4ce5272f..2a23ce87` 共 2 个提交**：
  - **内存占用与 TLS/中继缓冲深度优化（`#547`）**：
    - 已扩容的 TCP 复制中继缓冲区在刷写完毕并空闲 60–120 秒后原地缩容回 `8 KiB`，并在收到 EOF 排空前即时释放，显著降低长连接场景下 Android 常驻内存；
    - 跨 DoT/DoH DNS 与 HTTP 探活共享 BoringSSL TLS 上下文，将 ECH 发现缓存上界限制为 256 条，修剪 TCP 嗅探负缓存时回收超大底层容器，并新增可选 `jemalloc-stats` Cargo 特性；
    - 同步上游 Alpine 3.24 原生 musl 构建脚本与文档更新（`honk-android` 本地交叉编译管线 [`build.sh`](./build.sh) 保持独立兼容）。
  - **仅在 Linux 目标编译 `libsystemd`（`#532`）**：将 `libsystemd` 移入 `[target.'cfg(target_os = "linux")'.dependencies]`。
### 内嵌 Doona WebUI 改进
- **全局出站独立持久化与独立保存**：将「活动」页与小组件中的「全局出站（`doona-global-outbound`）」拆分为与当前出站模式解耦的独立配置，支持独立选择与保存/应用全局出站目标，补齐中英文多语言提示与对应前端单元测试。
- 内嵌 WebUI 上游基线保持对齐 `Zakkaus/doona` `0ed10b6`（`main` 最新）；完整保留 `v1.0.7` 的 GKI 6.1/6.6 eBPF `BTF_FUNC_GLOBAL` 校验器修复，并基于 `2a23ce87` 重新生成与校验 [`patches/honk-android.patch`](./patches/honk-android.patch)（`git apply --check` 通过）。

## v1.0.8 (2026-11-26)

### 合并上游 `daeuniverse/honk` 主线至 `4ce5272f`
- **合并上游 `00be4f01..4ce5272f` 共 9 个提交**：
  - **全策略组空闲探活自动暂停（`#527`）**：将空闲自动暂停健康探测扩展至全部策略组策略（不仅限于 `urltest`），在无活跃流量期间自动挂起后台探活并在下次拨号时即时唤醒，显著降低 Android 端后台待机功耗与无效探活流量；
  - **修复 Clash 订阅 Hysteria2 端口跳跃别名合并（`#544`）**：合并等价的 `ports` / `mport` 等端口跳跃别名并保留节点身份与连接复用；
  - 合并连接池超时边界修复（`#539`）、文档对齐（`#540`）、发布条目整理（`#543`）及测试/CI 稳定性改进（`#537`、`#538`、`#541`、`#542`）。
- 完整保留 `v1.0.7` 的 GKI 6.1/6.6 eBPF `BTF_FUNC_GLOBAL` 校验器修复（`wan_egress_l3/l2` 最大链式栈深 `416B`、`lan_ingress_l3/l2` `288B`/`384B`），并基于 `4ce5272f` 重新生成与校验 [`patches/honk-android.patch`](./patches/honk-android.patch)（`git apply --check` 通过）。

### 合并上游 `Zakkaus/doona` 内嵌 WebUI 主线至 `0ed10b6`
- **合并上游 `c7f29e3..0ed10b6` 共 9 个提交**（完整保留 Android 内存 8 项指标与双端核心更新适配）：
  - **节点页支持代理链（Proxy Chain，`#701`、`#702`）**：原生支持读取、展示、新增与编辑 2–4 跳代理链节点，并自动校验跃点协议组合与删除引用保护；
  - **策略组支持出口节点（`exit`，`#703`）**：策略组编辑弹窗新增组出口节点配置，并在订阅刷新被代理链/组出口引用拦截时给出明确提示；
  - 同步上游 Doona `0.1.0-rc.7` 元数据、中英文多语言词条与上游许可更新（`#697`–`#700`、`#704`、`#705`）；TypeScript 类型检查、i18n 检查与 251 个前端测试文件（4,418 项测试）全部通过。

## v1.0.7 (2026-11-25)

### 修复 Linux 6.1 GKI 无 TCX 设备上 `wan_egress_l3` Verifier 1M 指令超限（Fixes #2）
- **根因定位**：
  - `wan_egress_prelude`、`do_tproxy_wan_egress_tcp_entry`、`do_tproxy_wan_egress_udp_entry` 与 `fragment::record` 原为 `LOCAL`（static）子程序；在 `wan_egress_l3` 中由 `l3_link_h_len` 引入的 `0/14` 分支会在每层 static 调用间做状态笛卡尔积叠加（Issue #2 实测在 6.1 GKI 上触及 `1,000,001 > 1,000,000`、`total_states=60216`）。
  - `do_tproxy_wan_egress_udp` 将 `fast_path_decision` 内联了两次（缓存命中与未命中分支各一份，单函数达 2,835 条指令），且热路径上 `RedirectTuple`、IPv6/ETH/TCP 拷贝、MAC 清零与 conntrack 仍残留多处 `memset`/`memmove` 逐字节循环。
- **核心修复**：
  - **升级平级分发子程序为 `BTF_FUNC_GLOBAL`（`extern "C"`）**：在 `crates/honk-ebpf/src/{egress,ingress,fragment}.rs` 导出 `honk_wan_egress_{prelude,tcp,udp}`、`honk_lan_ingress_{prelude,tcp,udp_pre,udp_route}` 与 `honk_fragment_record` 为全局 BPF 函数，使 Linux 5.13+ / 6.1 / 6.6 Verifier 对每个子程序独立验证一次并缓存函数摘要，消除 L3 多链路头长度状态乘法爆炸。
  - **合并 `fast_path_decision` 重复内联**：`honk_wan_egress_udp` 指令数由 2,835 降至 1,860（-34.4%）。
  - **彻底清零路由路径 `memset`/`memmove`/`memcpy`**：新增 `RedirectTuple::write_from_tuples`、`flow::redirect_{identity,incarnation}_for_tuples`、`claim_udp_preparing_scratch`、定长非对齐字拷贝 `copy_unaligned_bytes` 与 volatile `zero_mac()` / `padding` 写入；全部路由 TC 函数中的 `memset`/`memmove`/`memcpy` 调用降至 **0**，`wan_egress_l2/l3` 最大调用链栈深从 `448B` 降至 `416B`（`lan_ingress_l2/l3` 降至 `384B`）。
- **真机实测验证（Android 16 GKI `6.6.118`，`BPF_LOG_STATS`，全部 8/8 TC 程序 `LOAD OK`）**：
  - `wan_egress_l3`：验证指令数 **`328,888 → 128,040`**（**-61.1%**），总状态 **`18,990 → 7,072`**（**-62.8%**），峰值状态 `2,785 → 1,908`，`xlated` 字节 `77,120B → 68,176B`，L3 与 L2 仅差 82 条验证指令（`128,040` vs `127,958`）。
  - `lan_ingress_l3`：`64,031 → 40,420` 指令（**-36.9%**）；`lan_ingress_l2`：`42,646 → 40,350` 指令。

### 合并上游 `daeuniverse/honk` 主线至 `v0.1.0-beta.7`（`00be4f01`）
- **合并上游 `7cd8b13c..00be4f01` 共 9 个提交**：
  - 支持代理链（Proxy Chain）节点语法与路径组装（`#510`）、route chain 与策略组 `exit` 字段（`#511`）及基于流隧道承载的代理链 UDP 转发（`#512`）；
  - 修复路由规则空行解析忽略（`#535`）及安全更新 `url` 依赖至 `2.5.9`（`RUSTSEC-2026-0592`，`#534`）；
  - 升级 workspace 工具链至 **Rust `1.100.0`**（`#533`）并收集发布 `v0.1.0-beta.7`（`#536`）；同步 Doona `webui/package.json` 版本标识至 `0.1.0-rc.7`（保留全部 Android 内存遥测与核心更新面板适配）。
- 重新生成并校验 [`patches/honk-android.patch`](./patches/honk-android.patch)（基于 `00be4f01`，`git apply --check` 通过）。

## v1.0.6 (2026-11-24)

### 同步上游 `Zakkaus/doona` 主线至 `c7f29e3` 并接入内置 WebUI 自动构建管线
- **合入 Doona 源码仓库 `webui/`（标准版 + Lite 版）**：
  - 完整合并 [`Zakkaus/doona`](https://github.com/Zakkaus/doona) 主线截至 `c7f29e3` 的全部改动，并将 [`build.sh`](./build.sh) 接入自动编译与裁剪打包流程（同时保留 `FETCH_DOONA=1` 回退路径与 [`webui/tools/ci-changes.test.mjs`](./webui/tools/ci-changes.test.mjs) UTF-8 路径校验修复）。
  - 上游核心 [`daeuniverse/honk`](https://github.com/daeuniverse/honk) 主线确认已对齐最新提交 `7cd8b13c`。

### Android 独立叶子 cgroup 隔离与 Doona「内存」板块全 8 项指标完整适配
- **消除「内存」面板 `—` 缺失项**：
  - `crates/honk-core/src/lib.rs` 新增 `ensure_dedicated_cgroup()`，当 `honk-core` 在 Android 上处于根 cgroup 时自动开启子树控制并迁入独立叶子节点 `/sys/fs/cgroup/honk`；`boxproxy/boxctl/src/resource.rs` 同步新增 `ensure_honk_unbounded_cgroup()` 并为 `honk` 优先分配独立 `/honk` cgroup。
  - `crates/honk-core/src/native_api/telemetry.rs` 在 `/api/v1/capabilities` 中补充声明 `cgroup.limit_bytes`（使 Doona 在未配置内存硬上限时明确渲染 **`未设上限`** 而非 `—`），与 `/api/v1/runtime/memory` 协同完整展示 Doona「系统状态 → 内存」卡片全部 8 项指标：**常驻内存**、**cgroup 已用**、**cgroup 上限**（`未设上限` 或具体配额）、**cgroup 范围**（`本服务`）、**超过高水位次数**、**OOM 次数**、**OOM 终止次数**、**eBPF 内核内存**。
- **修复高并发观测下的 `hook_observation_incomplete` 假性降级**：
  - `crates/honk-core/src/ebpf/real/programs.rs` 将 `ProgramLoader::try_object()` 从非阻塞 `try_lock()` 调整为 5ms 有限等待 `try_lock_for(5ms)`，并在 `observation.rs` 中对无法获取已加载程序 ID 的观测保持 `Unknown` 而非误报 `DatapathObservationError::Hooks`，消除 Doona 页面并发轮询时偶发的「数据路径降级」闪现。

### WebUI 与 APK 双端新增 `honk` 核心检测更新与在线热替换重启
- **Native API `/api/v1/x-honk/core/update`（`GET` 检查 / `POST` 执行更新）**：
  - 新增 `crates/honk-core/src/native_api/core_update.rs` 及对应单元测试，直接对接 `Wcoom/honk-android` GitHub Releases（通过本机与代理出站链路回退请求 GitHub API 与 Releases HTML），下载 `honk-android-arm64` 与 `SHA256SUMS.txt` 并执行严格 SHA-256 校验、ARM64 ELF64 文件头与可执行试跑验证，随后原子替换可执行文件并分离拉起新进程重连原 `box.pid` 与自启环境。
  - 同步接入 Doona 标准版 **设置 → 核心更新**（[`CoreUpdateCard.tsx`](./webui/src/features/settings/CoreUpdateCard.tsx)）、**系统状态**「检查核心更新」入口及 Lite 版 **关于** 面板（[`AboutPanel.tsx`](./webui/apps/lite/src/AboutPanel.tsx)）。
- **`BoxProxy Honk` APK 内置核心更新支持**：
  - 在 `BoxProxy Honk` **工具 → 更新核心** 中内置 `Honk` 更新源（`Wcoom/honk-android`，资产 `honk-android-arm64`，本地版本正则兼容 `honk(?:-core)?`），支持自动迁移旧配置、一键比对本地/远端版本及在线重装升级。

### 升级共存客户端至官方 BoxProxy `v214` (`26.11.23.aa98568`)
- 基于官方新版 BoxProxy **`v214` (`26.11.23.aa98568`)** 重新移植共存包名 **`com.boxproxy.honk`**（应用名 `BoxProxy Honk` / 磁贴 `Box Honk`），修复 `t50.a` 关于页致谢寄存器冲突、`cr0` / `xe0` 哈希分派缺失（恢复首页实时网速与原生「面板」页 Clash API 策略/规则/连接/流量图），完整保留独立开机自启脚本 `/data/adb/service.d/boxproxy-honk.sh` 与内置 Doona WebUI 入口。

## v1.0.5 (2026-11-23)

### 合并上游 `daeuniverse/honk` 主线至 `7cd8b13c`
- **同步上游提交 `7cd8b13c`（`fix(relay): bound copy drain from the first EOF (#526)`）**：
  - 用户态 TCP 复制中继自首次读到 EOF 起以单调时钟严格约束 30 秒空闲排空超时（覆盖最终 flush 与写端半关闭），避免延迟调度无限延长空闲排空，并在超时截断时仅统计目的端实际接受的字节数。
  - 同步更新 `relay`、`vision` 与 `dns::transport::retry` 单元测试（40/40 relay、4/4 dns retry、130/130 `--features ebpf` 全部通过），并基于 `7cd8b13c` 重新生成与校验 `patches/honk-android.patch`。

### 升级共存客户端至官方 BoxProxy `v204` (`26.11.21.5e4c0b7`) 并完整对接开机自启动脚本
- **升级底座至官方 BoxProxy `v204` (`26.11.21.5e4c0b7`)**：
  - 完整移植 `com.boxproxy.honk`（`BoxProxy Honk` / 磁贴 `Box Honk`）独立包名与全组件共存隔离机制，可与官方原版 `com.boxproxy.box` (`v204`) 免卸载直接并存。
  - 完整对接 `Honk` 核心（`proxy_core_honk`）、锁定 `eBPF` 模式、`.dae` 配置选择（默认 `config.dae`）、`box.identity` 进程白名单、全链路 Clash API `external[-_]controller:` 兼容（首页实时速率/状态与原生「面板」页），以及首页「WebUI」一键直连内嵌 Doona 原生面板（`http://127.0.0.1:9527/ui/`）；完整保留新版 `boxbpf` 并内嵌静态 `honk` 版 `boxctl`。
- **完整对接并验证 BoxProxy 开机自启动脚本 (`/data/adb/service.d/boxproxy-honk.sh`)**：
  - 在 `BoxProxy Honk` 内置 **设置 → 开机自启** 开关中将自启脚本路径、临时写入文件与 Logcat 标签完整隔离为 `/data/adb/service.d/boxproxy-honk.sh`、`.boxproxy-honk.sh.tmp` 与 `BoxProxyHonkBoot`，开启/关闭互不干扰官方 `/data/adb/service.d/boxproxy-box.sh`。
  - 真机端到端实测执行 `/data/adb/service.d/boxproxy-honk.sh` 调用 `boxctl --db "$db" boot` 拉起 `honk-core v1.0.5`，确认 `boot.log` 全流程记录正常、数据路径健康且应用状态自动同步。
  - 一键部署脚本 `skill/honk-android/scripts/deploy_honk_android.sh` 新增 `--boot-autostart` 选项，并同步完善 `GUIDE.md` 与 `SKILL.md` 开机自启章节。

## v1.0.4 (2026-11-21)

### 修复配置 `lan_interface`（热点 / LAN 透明代理）时 `lan_ingress_l2/l3` 栈超限（Fixes #1）
- **LAN ingress 平级子程序拆分**：参考 `wan_egress_dispatch`，将 `crates/honk-ebpf/src/ingress.rs` 中的单一 `do_tproxy_lan_ingress`（304B 栈 + 嵌套 `stage_udp_decision` 152B + `send_flow_expired` 16B，在 GKI 6.6 上叠加至 `544B > 512B`）重构为平级子程序分派：
  - `lan_ingress_prelude`（56B，最大链深 128B）：包解析、VLAN/标记/广播过滤与协议分发；
  - `do_tproxy_lan_ingress_tcp_entry`（208B，最大链深 352B）：LAN TCP 完整流处理；
  - `lan_ingress_udp_pre_entry`（200B，最大链深 352B）：LAN UDP 缓存查找与 `bpf_sock_tuple` / `BpfFibLookup` 本地 socket 探测；
  - `do_tproxy_lan_ingress_udp_route_entry`（232B，最大链深 448B）：LAN UDP 路由、流状态发布与扁平化 `c_long` 返回的 `stage_udp_decision`。
- **全量 TC 栈深校验与真机验证**：全部 10 个 TC 入口程序（含 `lan_ingress_l2`、`lan_ingress_l3`、`wan_egress_l2`、`wan_egress_l3`）调用链最大栈深均控制在 `≤ 448B`（低于 512B 限制）；在 OnePlus 13 Android GKI 6.6 上使用 L2 `veth` 接口复现原 544B 报错并验证修复后 `lan_ingress_l2` 一次通过 Verifier 并成功绑定。

## v1.0.3 (2026-11-21)

### Android GKI Linux 6.1+ 全栈适配（兼容 6.1–6.5 与 6.6+）
- **Linux 6.1 eBPF Verifier 适配**：`crates/honk-ebpf-common/src/routing_policy.rs` 的 `write_name_byte` 在 volatile 回读偏移后增加 `& 0x3f` 掩码，清除寄存器 `id` 别名传递，消除 Linux 6.1 Verifier 在连续 UTF-8 替换写入中的死分支边界倒挂（`umin=48 > umax=45`）。
- **Linux < 6.6 `clsact` Netlink TC 自动回退与健康校验**：在 `netlink.rs`、`interface.rs`、`bindings.rs`、`attach.rs`、`observation.rs` 中新增 Netlink `clsact` qdisc / `cls_bpf` 过滤器管理与 `BindingHandle(Tcx | Netlink)` 句柄；Linux 6.6+ 仍保持原生 TCX 链路，Linux 6.1–6.5 在内核无 TCX 支持时自动回退至 `clsact`/`cls_bpf` 并完整接入 Doona `/api/v1/datapath` 健康校验。
- **Linux 6.1 `ROUTING_POLICY_ROOT` map-in-map BTF 适配**：`crates/honk-core/src/ebpf/real/routing.rs` 创建内层 `RoutingPolicyDescriptor` 数组时自动附带匹配结构体 BTF（含无 BTF 回退及单元测试），解决 Linux 6.1 `bpf_map_meta_equal()` 的 `timer_off` 冲突（`-ENOENT` vs `-EINVAL`）。
- **内核版本解析修复与默认门槛放宽至 6.1+**：`crates/honk-core/src/ebpf/real/mod.rs` 修复 `kernel_version()` 对带 `-android` 后缀补丁号的解析，`attach.rs` 将 Android 默认内核门槛放宽至 `6.1.0`（设置 `HONK_MIN_KERNEL=1` 仍恢复上游 `6.12.0`）。
- **测试与补丁同步**：同步补齐 `--features ebpf` 下 `BindingHandle` 与 `start_interfaces` 单元测试签名（130/130 通过），重新生成 `patches/honk-android.patch`。

## v1.0.2 (2026-11-21)

### 新版 BoxProxy (`v199 / 26.11.20.7fc0984`) 共存 APK 全面对接
- **升级底座至官方 BoxProxy `v199` (`26.11.20.7fc0984`)**：基于最新官方版本完整移植 `Honk` 核心适配与 `com.boxproxy.honk` 共存隔离机制，支持直接覆盖升级安装，并与官方原版 `com.boxproxy.box` (`v199`) 完美并存。
- **原生对接 `Honk` 核心与 `eBPF` 模式**：
  - 在客户端核心枚举与资源表新增 `Honk`（`proxy_core_honk`），自动锁定并仅允许 `eBPF` 运行模式，配置文件选择器原生支持 `.dae` 扩展名（默认 `config.dae`）。
  - 完整适配 `box.identity` 进程校验、首页实时状态与网速/流量卡片（兼容 `.dae` 中 `external_controller` 下划线键）、原生「面板」页 Clash API 仪表板（策略/规则/连接/趋势），以及首页「WebUI」一键直连内嵌 Doona 原生面板（`http://127.0.0.1:9527/ui/`）。
  - 完整保留新版 `boxbpf` 资源并内嵌静态 `honk` 版 `boxctl`，同步覆盖手动核心导入、备份/恢复白名单及全组件隔离（独立包名、应用名 `BoxProxy Honk`、磁贴 `Box Honk`、权限、Authority、通知广播与自启脚本 `/data/adb/service.d/boxproxy-honk.sh`）。

### 同步上游 `daeuniverse/honk` 主线与配置模板修复
- **合并上游提交 `8a7611e..8919784a`（5 commits / 52 files）**：同步上游协议栈与隧道层重构（`honk-protocol` / `honk-outbound` 等），重新生成 `patches/honk-android.patch` 并完成单元测试、ARM64 静态编译与真机端到端验证。
- **修复 `config.example.dae` 策略组名称引号问题**：移除 `group { ... }` 块头及路由目标 `default:` 中的多余单引号，修复初次使用模板启动时报错 `routing target is not a declared group or builtin` 的问题。

## v1.0.1 (2026-11-21)

### 与官方原版 BoxProxy 共存升级 (`com.boxproxy.honk`)
- **独立包名与应用标识**：将 APK 包名更改为 **`com.boxproxy.honk`**，桌面应用名称设为 **`BoxProxy Honk`**，通知栏快捷开关磁贴设为 **`Box Honk`**，支持与官方原版 `com.boxproxy.box` **免卸载直接并存安装**。
- **全组件隔离**：同步隔离 `AndroidManifest.xml` 签名权限、`androidx-startup` Provider Authority、通知栏控制广播 Action/Extra、备份文件名前缀，以及开机自启脚本路径（`/data/adb/service.d/boxproxy-honk.sh`），彻底避免与原版配置、数据库或自启脚本产生冲突。
- **工具链与配置同步**：更新 `boxctl` 默认目录探测、推荐配置模板 `config.example.dae`、一键部署脚本 `deploy_honk_android.sh`（默认指向 `com.boxproxy.honk`，支持 `--pkg` 参数自定义且在宿主机直接完成 SQLite `runtime_profile` 预配置）及全部文档。

## v1.0.0 (2026-11-20)

### Android 平台核心移植 (`honk-core` / `honk-ebpf`)
- 完整适配 Android ARM64 GKI Linux 6.6 内核 eBPF 透明代理数据面（`cgroup` + `tc` + `daens` + `sk_lookup`），静态链接 `aarch64-unknown-linux-musl` + `jemalloc`，支持蜂窝/Wi-Fi 网卡动态切换自动解绑与重挂。
- 启用 `ebpf,rprx,clash-api,native-ui,jemalloc` 全特性构建，内置原生 **Doona** 面板资源（`ui: 'embedded'`），单文件即可同时提供 Clash API 与原生 Doona 面板。
- **Android 6.6 GKI 内核 UDP 接收跟踪支持**：为 `honk-ebpf` / `honk-core` 增加 ARM64 `kprobe`/`kretprobe` 自动回退（挂载 `__skb_recv_udp`、`udp_recvmsg`、`udpv6_recvmsg`），消除 `udp_trace_unavailable` 降级告警并完整保留内核 UDP 流追踪证据。
- **完整 eBPF 数据路径内核钩子校验**：通过 `BPF_PROG_QUERY` 对 cgroup、`daens` `sk_lookup` 与 `dae0peer` TCX 链进行实时内核态校验，使 Doona 数据路径状态完整显示为 `活动 (active)` / `挂钩: 已附加 (attached)` / `健康: 健康 (healthy)`。
- **原生 Doona 全功能解锁 + UDP/QUIC 全开**：支持本机环回免密管理授权、`--store db` 配置库修订历史与导入（与本机 Clash API 共存）、后台常驻流程/日志记录（`HONK_RECORD_ALWAYS=1`）、完整 UDP/QUIC 转发及节点评分 QUIC 探测。
- 优化编译参数，加入 `--remap-path-prefix` 脱敏构建路径，确保发布二进制不含本机路径信息。

### Bug 修复（基于 22 小时实机长稳压测日志）
- **修复 DNS 响应 QNAME 大小写敏感校验 Bug**：`crates/honk-core/src/dns/response.rs` 改为按 RFC 1035/4343 使用 `eq_ignore_ascii_case` 校验响应问题段域名，解决 DoH 上游将大写域名规范化为小写时被误判 `QuestionMismatch` 并返回 `SERVFAIL` 的问题。
- **修复 Android 平台 Bootstrap DNS 单点丢包与回退失效**：`crates/honk-outbound/src/bootstrap.rs` 新增 UDP 1 秒自动重传与 `fallback_resolver` 自动兜底（启动与热重载同步接入），避免 Android 缺少 `/etc/resolv.conf` 时在切网瞬间触发 `SERVFAIL`。
- **消除 Clash API 启动绑定告警**：默认配置模板将 `clash_api.external_controller` 收紧为 `127.0.0.1:9090`。

### BoxProxy 与 `boxctl` 集成
- 升级 `boxproxy/boxctl` 支持 `honk` 核心、`ebpf` 模式、`startup-config` 同步、过期 `box.identity` 清理及新版 BoxProxy CLI 子命令。
- 适配 BoxProxy ARM64 APK 原生支持 `Honk` 核心选择、首页运行状态卡片、Clash API 仪表板以及 **WebUI 直连 `http://127.0.0.1:9527/ui/`（原生 Doona 面板）**。
