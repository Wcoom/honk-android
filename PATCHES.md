# honk-android：对上游 honk 的改动清单

本补丁以 `daeuniverse/honk` 的 `main` 分支提交 [`69b7d088`](https://github.com/daeuniverse/honk/commit/69b7d08842cbef3b7b543490fac3ed7d17663e41) 为基线。`patches/honk-android.patch` 中的路径均相对于 `src/`，排除 `target/`、被忽略的 `AGENTS.md`、`__pycache__/` 和 Python 字节码。

## 1. eBPF 数据面：适配 Android GKI 6.1+ / 6.6+ Verifier（1M 指令上限 + 512B 栈上限）

- `crates/honk-ebpf-common/src/conn.rs`、`crates/honk-ebpf-common/src/lib.rs`、`crates/honk-ebpf-common/src/routing_policy.rs`：
  - 新增 `zero_in_place_volatile<T>(ptr: *mut T)`，按对齐字宽以 `write_volatile` 展开定长清零指令，彻底阻止 LLVM 将结构体清零合并成 `aya_ebpf::memset` 逐字节循环（verifier 对逐字节循环每次迭代派生新状态，在 L2/L3 多分支下会放大数十万条验证指令）。
  - 新增 `RedirectTuple::write_from_tuples` 逐字段 volatile 直写 40B 重定向键（含 `[u8; 3]` 填充），配合 `flow::redirect_{identity,incarnation}_for_tuples` 消除栈临时量与 `memset(3)`。
  - `ParseTransportCtx::zero_in_place` 改用 `zero_in_place_volatile`。
  - `write_name_byte` 在 volatile 回读偏移后增加 `& 0x3f` 掩码，清除寄存器 `id` 别名传递，解决 Linux 6.1 Verifier 连续 UTF-8 替换写入时的死分支边界倒挂（`umin=48 > umax=45`）。
- `crates/honk-ebpf/src/egress.rs`、`crates/honk-ebpf/src/ingress.rs`、`crates/honk-ebpf/src/fragment.rs`：
  - **平级分派 + `BTF_FUNC_GLOBAL` 独立验证（Fixes #2）**：将 WAN egress 与 LAN ingress 重构为平级分派入口并导出为 `BTF_FUNC_GLOBAL` 全局 BPF 函数——`honk_wan_egress_{prelude,tcp,udp}`（64B / 288B / 264B 栈）、`honk_lan_ingress_{prelude,tcp,udp_route}`（88B / 224B / 160B 栈）、`honk_lan_ingress_udp_pre`（200B 栈，单参数 `ctx`）以及 `honk_fragment_record`（56B 栈）。在保持总调用链栈深 ≤ 416B（`wan_egress_*`）/ ≤ 384B（`lan_ingress_*`）的同时，让 Linux 6.1/6.6 Verifier 对每个全局函数仅验证一次并复用摘要，彻底消除 L3/L2 入口状态乘法爆炸（真机 GKI 6.6.118 上 `wan_egress_l3` 验证指令从 `328,888` 降至 **`128,040`**，降幅 **-61.1%**）。
  - **合并 `fast_path_decision` 双份内联**：在 `do_tproxy_wan_egress_udp` 中统一缓存命中与路由未命中后的出口，将 `honk_wan_egress_udp` 由 2,835 指令压降至 1,860 指令。
  - 新增 `fill_handoff_fresh`、`zero_mac()` 逐字段 volatile 直写 `RoutingHandoffEntry` 与 MAC 数组。
- `crates/honk-ebpf/src/maps.rs`、`contrack.rs`、`contrack/tcp.rs`、`contrack/udp.rs`、`tcp_binding.rs`：
  - `CONNTRACK_SNAPSHOT_MAP` 改为与 `FlowMapValue<ConnState>` 同布局的 `ConnSnapshotSlot`（80B），新增 `conntrack_output_flow_value`、`claim_udp_preparing_in` 与 `claim_udp_preparing_scratch`，使 `CONN_STATE_MAP.insert` 直接使用 per-CPU map 槽位而非在栈上构造 80B 的 `FlowMapValue` 临时量。
- `crates/honk-ebpf/src/transport.rs`、`route.rs`、`auxiliary.rs`、`event.rs`：
  - 在 `transport.rs` 新增编译期展开的 `copy_unaligned_bytes` 替换跨 map 的 ETH/TCP/UDP/IPv6 拷贝，消除 `memmove`；并将 `parse_slow`、`fill_tuples`、`build_input`、`evaluate_policy`、`honk_normalize_process_name`、`prep_redirect_to_control_plane`、`send_dae_event` / `send_flow_expired` 等处的 `write_bytes` / `mem::zeroed()` 全部替换为 `zero_in_place_volatile`，实现全部路由 TC 函数 **0 个 `memset`/`memmove`/`memcpy` 调用**，全部 8/8 TC 程序在真机上 `LOAD OK`。

## 2. Android 策略路由与默认接口探测

- `crates/honk-ebpf-common/src/lib.rs`、`crates/honk-config/src/config.rs`：
  - 将 `DAE_BYPASS_MARK` 及 `GlobalConfig::effective_so_mark()` 默认值从 `0x100` 调整为 `0x1000_0000`。Android netd 的策略路由规则（`31000: from all fwmark 0x0/0xffff iif lo lookup <net_table>`）要求 `fwmark` 低 16 位为 0，否则落入 `32000: unreachable` 导致 `ENETUNREACH`。
- `crates/honk-config/src/config.rs`、`crates/honk-core/src/ebpf/interface.rs`、`crates/honk-core/src/ebpf/real/interface_state.rs`：
  - 新增 `default_route_interfaces`、`default_route_interface_v4_by_udp_probe`、`default_route_interface_v4_by_socket_probe`、`default_route_interface_v6_by_socket_probe` 以及 `parse_android_netd_default_ifindices`（解析 `/proc/net/fib_trie` 中全部 `Id <1000 + ifindex>:` 策略路由表兜底）：
    - 独立探测 IPv4 与 IPv6 默认出口并在 `auto` 模式下同时绑定双栈 WAN 接口与对应 `accept_ra`/`rp_filter` sysctl；
    - `getifaddrs` 与拓扑探测均过滤 `DOWN`（非 `IFF_UP`）网卡，`fib_trie` 回退优先选择 `UP+RUNNING` 网卡并跳过 `lo`/`dummy0`/`dae*`，使 `wan_interface: auto` 在 `/proc/net/route` 为空或 Wi-Fi/蜂窝并存的 Android 上可靠绑定真实活动网口。
- `crates/honk-core/src/control/lifecycle/tc.rs`、`crates/honk-config/src/config.rs`：
  - 导出 `interface_host_cidrs` 并将 `warn_lan_self_protection` 检查范围收窄至实际绑定的 `lan_roots` 接口地址，消除开启热点 `lan_interface` 时因 WAN 蜂窝 IP 触发的误报警告。

## 3. 内核版本门禁、cgroup 自动升级、Linux 6.1 clsact/BTF 回退与 Android 自包含运行

- `crates/honk-core/src/ebpf/real/{attach.rs,mod.rs,bindings.rs,observation.rs,routing.rs}`、`crates/honk-core/src/ebpf/interface.rs`、`crates/honk-core/src/netlink.rs`：
  - 修复 `kernel_version()` 对带 `-android` 后缀补丁号的解析，将默认内核版本门禁从 `6.12.0` 放宽至 `6.1.0`（设 `HONK_MIN_KERNEL=1` 可恢复上游 `6.12.0` 门禁）。
  - 新增 `BindingHandle(Tcx | Netlink)` 与 Netlink `clsact` qdisc / `cls_bpf` 过滤器管理：Linux 6.6+ 保持原生 TCX 链路，Linux 6.1–6.5 无 TCX 时自动回退至 `clsact`/`cls_bpf` 并同步接入 `/api/v1/datapath` 钩子健康校验。
  - `routing.rs` 创建 `ROUTING_POLICY_ROOT` 内层 `RoutingPolicyDescriptor` 数组时仅在 `used_btf` 返回 `EINVAL` 时回退无 BTF 描述符，并透传底层 `aya::maps::MapError`，解决 Linux 6.1 `bpf_map_meta_equal()` 的 `timer_off` 冲突。
  - 新增 `upgrade_android_cgroup_legacy_hooks`（仅在 Android 运行时 `is_android_runtime()` 执行）：启动时自动检查根 cgroup 上 honk 所需的 9 类 hook，若存在 `attach_flags == 0` 的 Android legacy BPF 程序，自动原地无损升级为 `BPF_F_ALLOW_MULTI`。
- `crates/honk-core/src/lib.rs`、`crates/honk-core/src/daens.rs`：
  - 自动探测 `/apex/com.android.conscrypt/cacerts` 与 `/system/etc/security/cacerts` 设置 `SSL_CERT_DIR`；
  - 实例锁路径支持 `HONK_RUN_DIR`，无 `/run` 时自动回退至 `/data/local/tmp/honk-core.lock`；
  - 无 `/var/run`（如 Android erofs 根分区）时静默跳过 `ip netns` 兼容 bind-mount；
  - 新增 `-t`（测试配置并退出）、`-d <data_dir>`、`-f <config>` 命令行兼容别名，直接对接官方 BoxProxy (`boxctl`)。

## 4. DNS 健壮性与 Android Bootstrap 双栈容错

- `crates/honk-core/src/dns/response.rs`、`crates/honk-core/src/dns/response/tests.rs`：
  - 修复上游 DNS 响应 QNAME 大小写敏感比较缺陷（改为按 RFC 1035 / RFC 4343 使用 `eq_ignore_ascii_case`），避免 DoH 上游将大写查询名规范化为小写时误触发 `QuestionMismatch` 并返回 `SERVFAIL`。
- `crates/honk-outbound/src/bootstrap.rs`、`crates/honk-core/src/lib.rs`、`crates/honk-core/src/control/reload/transaction.rs`：
  - 守护进程启动和热重载时同步 `GLOBAL_FALLBACK`，有界 deadline 大于 600ms 时为 `fallback_resolver` 预留至少约 40% 的剩余时间。配置兼容性报告仅在由宿主指定备用 DNS 的嵌入模式下将此字段标记为未使用。

## 5. Android 6.6 GKI 内核 UDP 接收跟踪与数据路径钩子全量健康校验

- `crates/honk-ebpf/src/receive_trace.rs`、`crates/honk-core/src/ebpf/real/receive_trace.rs`：
  - 新增 `RECEIVE_ACTIVE_TASK` BPF Map 与 5 个 ARM64 `#[kprobe]` / `#[kretprobe]` 回退程序（挂载 `udp_recvmsg`、`udpv6_recvmsg`、`__skb_recv_udp`）；当 Android 6.6 GKI 内核对 `fentry`/`fexit` 返回 `ENOTSUPP (524)` 时自动回退到 kprobe 路径，消除 `udp_trace_unavailable` 降级并保留完整内核 UDP 流追踪能力。
- `crates/honk-core/src/ebpf/real/bindings.rs`、`crates/honk-core/src/ebpf/real/observation.rs`：
  - 新增 `query_target_progs`（通过 `BPF_PROG_QUERY` 实时核查根 cgroup 与 `daens` netns `sk_lookup` 钩子）及 `observe_named_tc`（进入 `daens` 核查 `dae0peer` TCX 链），使 `/api/v1/datapath` 在全部钩子正常时准确上报 `state="active"`、`hooks="attached"`、`health="healthy"`。

## 6. 原生 Doona 面板全功能解锁、双 API 共存与核心在线更新

- `crates/honk-config/src/experimental.rs`、`crates/honk-core/src/native_api/{config.rs,settings.rs,store/startup.rs}`、`crates/honk-core/src/lib.rs`：
  - 保留 `NativeApiConfig::admin_authorized()` 统一管理写授权判定；自安全审计起仅对 bearer `secret` 或密码登录返回 true，`allow_anonymous_loopback` 仅提供受限只读访问，永不授予 `config_write: true`、`--store db` 提升或管理写权限。
  - 允许守护进程 `--store db` 与本机回环 `clash_api`（`127.0.0.1:9090`）共存，同时驱动官方 BoxProxy 原生「面板」与「WebUI（Doona）」。
  - DB 守护进程的首次导入、再次打开、在线校验、保存、热重载和地理数据更新均用 `--data-dir` 补全默认目录，避免省略路径时误报 403。首次导入先核对原配置与去密副本，显式冲突仍拒绝。嵌入式 TUN 保留上游目录和 Clash API 限制。
  - `native_api/dns/cache.rs` 如实上报 `coverage.persistent`（改为读取 `state.dns.persistence().is_some()` 而非硬编码 `false`），使 Doona 准确显示 DNS 持久化缓存状态。
  - 官方 BoxProxy 的 `startup-config.dae` 仅在匹配真实用户源文件、显式 credentialed `config_write: true` 且目录兼容时自动提升为 `--store db`。不满足条件则保持原有只读或文件模式。默认按需记录。匿名回环永不授予配置写权限；即使为只读仪表盘保留匿名回环，配置源/导出、节点/预览/分享链接与 provider 等含凭据或敏感内容的端点仍要求认证，且不能据此修改要求认证的持久设置。
- `crates/honk-core/src/lib.rs`（`ensure_dedicated_cgroup()`）、`crates/honk-core/src/native_api/telemetry.rs`：
  - 当 `honk-core` 运行于 Android 根 cgroup 时，自动开启 `cgroup.subtree_control` `+memory` 并迁入独立叶子 cgroup `/sys/fs/cgroup/honk`（无 cgroup v2 memory 时回退 cgroup v1 memory 挂载点），同时声明 `cgroup.limit_bytes` 使 Doona 完整显示内存板块全部指标。
- `crates/honk-core/src/native_api/{core_update.rs,types.rs}`、`crates/honk-core/src/{main.rs,native_api.rs}` 与 `webui/`：
  - Doona 基线为 `Zakkaus/doona` 的 `a421682f`，版本仍为 `0.1.0-rc.10`。支持策略组重命名、监听密钥下编辑组/规则/DNS、设备代理作用域、DNS 统计与上游列表、节点链接预览及 WireGuard 节点管理。标准版与 Lite 版均保留核心在线更新卡片，通过 `GET/POST /api/v1/x-honk/core/update` 对接核心，并在 [`build.sh`](./build.sh) 构建时嵌入核心。

## 7. 高通蜂窝数据面旁路、直连 DNS/核验可靠性与 Android 切网修复

- `crates/honk-ebpf/src/{routing.rs,egress.rs,ingress.rs,flow.rs,contrack.rs,contrack/udp.rs}`：
  - 修复 `do_tproxy_dae0_ingress` 的 LAN 重定向包类型与 headroom 扩容（Closes `#10`）：
    - `from_wan == 0` 传 `PACKET_OTHERHOST (3)` 而非 `PACKET_BROADCAST (1)`，`from_wan != 0` 保持 `PACKET_HOST (0)` 与 `BPF_F_INGRESS`。
    - 新增 `ensure_lan_egress_headroom`（`LAN_EGRESS_MIN_HEADROOM = 64`，跳过 `gso_segs > 1` 的 TCP GSO 帧）：在 `from_wan == 0` 重定向前调用 `bpf_skb_adjust_room(BPF_ADJ_ROOM_MAC, BPF_F_ADJ_ROOM_FIXED_GSO)` 执行 `+64` / `-64` 零净变更扩展，触发 `skb_cow_head` 补足 `veth` (`dae0peer`, `needed_headroom=0`) 仅留 2B headroom 的 UDP/原始回复并解除克隆，彻底消除 Broadcom `bcmdhd4389`（`HOST_SFH_LLC`, `needed_headroom = 8`）因 `dhd_ether_to_8023_hdr` 报 `BCME_BUFTOOSHORT` → `BCME_NORESOURCE` 引发的 flowring 队头死锁。OnePlus 13 真实 `wlan2` SoftAP + 电脑 `wlp1s0` + 本地 SOCKS5 代理隔离 `tracefs` kprobe A/B 实测：基线 `v1.0.19` 5/5 UDP DNS 回复 headroom=2B（< 8B），候选 `v1.0.20` 4/4 UDP DNS 回复 headroom=66B、23/23 TCP 代理回复 headroom=246–254B（0 包 < 64B，0 cloned，`CHECKSUM_PARTIAL` 完整保留），DNS/TCP/HTTPS 全部通过。
  - 新增 `bpf_sock_is_honk_bypass(sk)` 检查源 socket `sk->sk_mark`（不被高通 `qcom_qos_reset_POSTROUTING` 抹除），并在 `do_tproxy_wan_egress` 前置结合 `control_plane_pid` 放行 `honk` 自身出站 TCP/UDP；
  - `do_tproxy_wan_ingress` 新增 `wan_ingress_udp_is_honk_socket()`（`#[inline(never)]`，`BPF_F_CURRENT_NETNS`）防止反向污染 `CONN_STATE_MAP`；
  - `do_tproxy_wan_egress_tcp` 与 `fast_path_decision` 对 `OUTBOUND_DIRECT && mark == 0 && (!dns || must)` 不抹除 mark 且返回 `TC_ACT_UNSPEC`；
  - 在 `ConnLifecycle` 中暴露 `is_native_direct`，对无用户态代理状态的已过期原生直连 UDP 条目重新按现行策略放行，消除 WAN/LAN 120s 空闲过期后长达 60s 的 `TC_ACT_SHOT` 丢包窗口；
  - 修复 `route.rs` `honk_normalize_process_name()` 中 `MaybeUninit::uninit().assume_init()` 未定义行为。
- `crates/honk-dns/src/cache.rs`、`crates/honk-core/src/dns/{service/name_resolution.rs,resolver.rs,upstream_pool/asis.rs,transport/doh.rs}`、`crates/honk-core/src/control/connection/routing.rs`：
  - 移除曾添加的 `DnsCache::lookup_asis_ips()` 与 `DnsResolver::resolve_for_verification()` 放宽路径（`asis` 跨源缓存扫描和 `bootstrap` 回退）：它们绕过路由策略/来源边界且违反 fail-closed 契约。`verification_answers()` 恢复为严格 `lookup_name()` 核验，`dial_mode: domain` 在缺少原始目的地址时返回 `Unavailable`，并新增 `verification_with_asis_fallback_fails_closed_without_bootstrap` 回归测试；
  - `upstream_pool/asis.rs` 新增 `400ms`/`1200ms` 阶梯 UDP 重传；
  - `DohClient::spawn_h2()` 启用 `25s`/`5s` HTTP/2 PING 心跳保活，主动淘汰蜂窝 CGNAT 静默半开连接；
  - `iface_watch.rs` 的 `RTMGRP_NETWORK_MASK` 补齐 `RTMGRP_IPV4_RULE (0x80)` 与 `RTMGRP_IPV6_RULE (0x40000)`，并将 `has_link_message` 扩展为 `has_network_message`（覆盖链路、地址 `20/21`、路由 `24/25` 与策略规则 `32/33` 事件），确保 Android 5G 蜂窝 / Wi-Fi 默认网络切换即时触发 eBPF 接管核验。

## 8. 上游已合入的修复与保留的 Android 补丁

- **`#569` 热重载后探活结果停止更新** 已由上游 `#677`（`e261b677`）合入。启用 Native API 时，`control/reload/transaction.rs` 先让旧的健康观测失效，再由 `install_health(&p.reused)` 开启新一轮观测。重载后旧探测结果会被拒绝，新结果可继续写入 `HealthHistory`。
- **修复 `#583` / `#606`（PPPoE 重拨或手机 Wi-Fi↔5G 切网后直连 UDP DNS `UdpPool` 永久卡死在 `ENETUNREACH`）**：
  - 采用上游 `ed548cf` 的 `send_retires_socket`。路由失效时旧分片停止接收新查询，允许在途查询完成；延迟 ICMP、`EMSGSIZE` 不触发整池关闭。保留成功发送或收到应答才刷新 `last_activity` 的逻辑。
- **`#605` 跨订阅重复节点导致地理数据更新失败** 已由上游 `#678`（`69b7d088`）合入。`native_api/offline.rs` 在 `rebase_subscription_nodes` 后调用 `drop_repeated_cached_nodes`，优先保留活跃订阅的节点。只有缓存副本时，按订阅声明顺序保留首份。静态节点的重复校验不变，Android 仍在 `native_api/config/coordinator/geodata.rs` 记录依赖校验失败的诊断码和原因。
- **修复 `#596`（启用 `nfqueue_enable: true` 运行时触发 `DirectArmed flow lost its initializer before activation` 致命退出）**：
  - 采用上游 `d251b0b6` 的单写锁激活和批量清理，取代下游独立的 `armed_at` 超时预算。取消操作等待已武装流完成，真实激活失败仍按上游处理。
- **修复 `#617`（单个节点 TLS 预检失败如非法 `pinSHA256` 阻断整个节点集与订阅发布）**：
  - 采用上游 `78b7ad7` 的解析期指纹校验，删除订阅、启动与热重载的重复过滤。错误指纹链接不会以无指纹形式进入运行时；其他 TLS 预检失败保留上游拒绝语义，只报告节点与输入类别。
- **改善 `#611`（代理 DoH 偶发 `SERVFAIL` 根因可见性与 H2 长连接保活）**：
  - `crates/honk-core/src/control/dns_control.rs` 将 `SERVFAIL` WARN 日志改为 `{error:#}` 完整打印底层原因链，并配合 `dns/transport/doh.rs` 的 25s/5s HTTP/2 PING 心跳保活主动淘汰陈旧代理 H2 会话。

## 9. Android 切网会话失效修复、Linux 6.18 适配与待机功耗治理

- **Wi-Fi ↔ 5G 切网全链路会话失效与 `UdpPool` `ECONNRESET(104)` 修复**：
  - `build.sh` 启用 `socket-protect` 特性激活 `NetworkEpoch`；`control/runtime.rs` 在 `ControlCommand::NetworkChanged` 联动 `runtime_registry.invalidate_network_state()` 与 `connection_pool.clear()`，并由 `lib.rs` 将代理 DoH 建连超时下限提升至 `6s`（消除切网后 3s 死连超时、FD 滞留与节点误标 dead）。
  - `dns/transport/udp_pool.rs` 在接收端将 `ECONNRESET`、`ENOTCONN`、`EPIPE` 视为断链，保留连续未知错误的退避上限。上游 `dns/upstream_pool.rs` 回收已停止或退役的主分片与附加分片。
- **息屏待机 CPU（`-83.6%`）与无线电/闪存唤醒治理**：
  - `native_api/telemetry.rs` & `native_api/server.rs`：缓存实时 cgroup 路径并每 30s 刷新一次 eBPF `memlock`（消除 1 Hz 全量扫 `/proc/self/fdinfo/*` 及读取 2×256 KB `/proc/self/mountinfo`），无客户端且无流量时自动降频至 5s。
  - `control/runtime.rs`：`run_tcp_admission_scaler` 迁至 `spawn_blocking`，无活跃连接且处于基准预算时跳过 `/proc/self/fd` 扫描。
  - `control/packet_sniffer.rs`、`subscription/supervisor.rs`、`clash_api.rs`：空闲/无订阅/无 UI 连接时完全挂起或退出（消除 4 Hz 与 1 Hz 空转定时器）。
  - `native_api/settings.rs`：恢复 Android 默认 `RecorderMode::Auto`（仍保留 `HONK_RECORD_ALWAYS` 显式开关），避免 `DATAPATH_FLAG_TRACE_ENABLED` 24/7 常驻。
  - `dns/transport/doh.rs`、`control/reload/warm.rs`、`honk-outbound/src/alive/runner.rs`、`control/cache.rs`、`control/janitor{,.rs,/tick.rs}`、`ebpf/real/iface_watch.rs`：DoH H2 空闲 90s 自动关闭、Selector 预热 60s 无流量降频、alive 恢复检测 60s 下限、SQLite 延迟样本脏检查、BPF janitor 自适应退避 `2s..10s`、netlink 对账 300s。
  - 旧版 `main.rs` 曾将 Android 默认 Tokio worker 数限制为最多 4 个。现已移除该上限，默认按系统可用并行度调度，详见 §13。
- **Linux 6.18 / Android 细节收敛**：
  - `daens.rs` & `ebpf/startup.rs`：仅在配置 `lan_interface` 时开启 `net.ipv6.conf.all.forwarding=1`，保护后台蜂窝 `rmnet_data*` 的 IPv6 SLAAC RA；
  - `ebpf/real/attach.rs`：`upgrade_android_cgroup_legacy_hooks` 收窄至实际挂载的 6 类 hook；
  - `ebpf/real/{mod,bindings}.rs`：`detach_hooks()` 增加幂等早退，消除退出阶段 3 次重复日志。

## 10. Linux 5.4 / 5.10 `compat-5x` 双对象数据面适配与 `#9` 连接归属冻结

- **双对象 `compat-5x` 兼容数据面（`crates/honk-ebpf`、`crates/honk-ebpf-common`、`crates/honk-core/src/{ebpf,daens,control,netlink,sysctl}.rs`、`crates/honk-outbound/src/util.rs`、`ci/ebpf-objects.sh`）**：
  - 新增 `compat-5x` feature 与内置 `honk-ebpf-compat` 产物，在缺失 `kernel_btf`、`SOCKMAP`、`SO_NETNS_COOKIE`、`freplace`、`RINGBUF` 的 Linux 5.4 / 5.10 / 5.15+ 内核自动启用，同时保持 Linux 6.1+ / 6.6+ / 6.18+ 现代路径零改动；
  - 实现 10 阶段 `COMPAT_STAGE_PROGS` 尾调用管线、`daens` IPv4/IPv6 `xt_TPROXY` 分发、`COMPAT_EVENT_RING` 兼容事件环、`SO_NETNS_COOKIE` inode 回退、`SO_RCVMARK` compat UDP/53 路径、Linux `< 5.7` `CgroupAttachMode::AllowMultiple` 共存与 5.4 `PnameSupport::Unavailable` 优雅降级；
  - `compat-5x` 下启用纯 TGID 绕过（`enable_tgid_socket_bypass` / `tag_socket_tgid` 向 `SOCKET_IDENTITY` 写入当前进程 TGID，eBPF 侧按 `control_plane_pid` 放行，暂不使用 `SO_MARK` / `sk_mark`）。
- **Linux 5.10 ARM64 编译型路由分片尾调用链（`crates/honk-core/src/control/routing_matcher/codegen.rs`、`crates/honk-core/src/ebpf/real/routing.rs`）**：
  - 将 `compat-5x` 进程名匹配展开上限限定为 `TASK_COMM_LEN`（16 字节），新增 `plan_tailcall_routing_chunks` / `emit_tailcall_routing_chunks` 将大策略拆分为 `1..=24` 个 `SCHED_CLS` 尾调用分片（默认 `3,500` insns/片，遇 ARM64 `< 6.1` `kcalloc` 引发的 `ENOTSUPP(524)` 自动回退至 `960` insns/片），规避 `order:4` 连续页分配失败；同时修正诊断重试 `log_level=2` 触发 `ENOSPC(28)` 时降级为 `log_level=1`。
- **修复 `#9` 连接链路与规则归属丢失（`crates/honk-core/src/{connection_tracker,control/connection,control/dns_control,control/udp_endpoint,dns/projection,native_api,observe/flows}.rs`）**：
  - 在 `ConnectionOwner` 准入阶段冻结 `NativeAttribution`（`chain`、`chain_source`、`rule_id`、`rule_expression`、`rule_source`），并为内核路由连接增加无锁 `cached_domain_bitmap` 补算，同步覆盖 Native API `/api/v1/connections` 与 Clash API `/connections`。

## 11. 发布前审计修复

- `crates/honk-core/src/native_api/{security.rs,native_api_test/security.rs}`：匿名回环（`allow_anonymous_loopback`）新增敏感端点拒绝（配置/配置源/导出、节点/预览/分享链接、provider），禁止仅关 `config_write` 仍泄漏节点凭据、分享链接与订阅 URL。
- `crates/honk-config/src/experimental.rs`、`config/config.example.dae`、`skill/honk-android/`：`admin_authorized()` 收紧为仅 credentialed，拒绝 `allow_anonymous_loopback + config_write`；模板改为默认禁用并指导生成高熵静态 `secret` 后启用，现有 `honk.db` 活动 revision 需重新导入或在备份后重建。
- `crates/honk-core/src/ebpf/real/events.rs`：compat-5x 事件环消费者仅在槽位 `seq` 命中时推进游标（写者抢占/乱序时重试而非永久丢事件），溢出跳过计数告警，空闲/查询失败自适应退避 50ms→250ms；新增 6 项确定性环状态机测试。该文件属上游 `CONTRIBUTING.md` §2 数据面路径，需人类维护者/领域专家复审。
- `crates/honk-core/src/native_api/{core_update.rs,core_update/tests.rs,types.rs}`：核心更新能力、状态与 `POST /api/v1/x-honk/core/update` 统一改用 `AdmissionProfile::Daemon.can_write(&state.settings)`（要求 `config_write && admin_authorized`），避免仅 `allow_anonymous_loopback` 的只读配置触发守护进程二进制替换；既有测试夹具显式启用 `config_write`，无授权路径仍返回 403。
- `crates/honk-core/src/lib.rs`：`acquire_instance_lock` 以 `O_NOFOLLOW|O_CLOEXEC` 和 0600 创建/打开实例锁，并校验是当前有效用户属主的常规文件，阻止符号链接覆盖与跨用户文件接管。
- `crates/honk-core/src/clash_api.rs`：Clash 1 Hz 流量采样改用无分配 `StatsManager::traffic_totals()`（溢出时回退原 `snapshot()` 累加），避免每秒复制全部分组/节点统计。
- `webui/src/features/settings/CoreUpdateCard.tsx`、`webui/apps/lite/vite.config.ts`：核心更新卡片在刷新中止后仍复位 `applying`；Lite 版通过 Vite `define` 注入根 `package.json` 版本，避免界面显示 `vundefined`。
- `build.sh`：仅当本地不存在 `webui/package.json` 且显式 `FETCH_DOONA=1` 时获取上游前端，存在本地 Doona 时始终本地构建以保留 Android 核心更新入口。
- `ci/ebpf-objects.sh`：eBPF 收据输入清单加入 `crates/honk-ebpf/build.rs`，避免其变更后继续复用陈旧对象。
- `toolchain/rustc-remap-wrapper`、`.gitattributes`：新增 eBPF 路径重映射包装器并约束 LF；该包装器已随发布提交纳入版本库。

## 12. v1.0.21 上游同步、审查精简与 eBPF 数据面优化

- **honk 同步**
  - 合入 [daeuniverse/honk `a0d602b3..3c38c326`](https://github.com/daeuniverse/honk/compare/a0d602b3...3c38c326) 的 11 个提交。
  - Shadowsocks 多跳 UDP 链（`#650`）、datapath 配置错误诊断（`#663`）、outbound 分配计数测试稳定化（`#665`）和 Native API 热重载应用地理数据下载 URL 与路由（`#666`）。
  - 优化单队列 TUN RX 与 Direct 套接字在活跃轮次的轮询（`#671`）、Aya 两段内核版本号回退修复（`#673`）及 DNS 复用 TCP 流失败后新建连接重试（`#679`）。
  - 同步 CI syslog 测试与 reload benchmark 构建（`#681`、`#684`）。由原生 `honk-io` 统一管理 XDP、TUN 与 bare TUN 的 I/O（`#685`）。通过 `Config` 限制 TUN GRO 的 `rcv_wnd`，默认 TCP 拥塞控制改为 BBR（`#686`）。
- **Doona 同步**
  - 合入 [Zakkaus/doona `d3caa943..a421682f`](https://github.com/Zakkaus/doona/compare/d3caa943...a421682f) 的 12 个提交，版本仍为 `0.1.0-rc.10`。
  - 节点列表记住地区筛选。批量测试遇到单个节点繁忙时继续处理其余节点，单次探测任务可并发测试多个节点。
  - 减少首页加载的节点页代码，修复语言切换竞态，并对重复警告去重。优化登录页文案与排版，更新 Qiangguo 调色板文案与站点链接。
  - 标准版与 Lite 版均保留 Android 核心在线更新入口。标准版 `CoreUpdateCard.tsx` 将 `status?.applying` 纳入忙碌判断。
- **代码审查与精简** 逐切片审查 `honk-ebpf`、`honk-ebpf-common`、`honk-io`、`honk-netstack`、`honk-config`、`honk-dns`、`honk-outbound`、`honk-core` 与 `webui/`。核心审查覆盖控制面、连接、热重载、Janitor、Native API、Clash API 和 eBPF 装载。清理冗余防御分支、重复校验、多余克隆和无用路径，并优化 `honk-io`、TUN、`honk-netstack` 与 `honk-outbound` 热路径。
- **eBPF 栈优化** `crates/honk-ebpf/src/{fragment.rs,route.rs}` 中，现代与 `compat-5x` 共用 `write_key_in_place`，单次原地写入 `FragmentKey`，并消除 `honk_normalize_process_name` 的 `assume_init()` 二次栈拷贝。`fragment::condemned`（40 B）、`honk_fragment_record`（56 B，75 条指令）、`honk_normalize_process_name`（24 B）及全部现代与 `compat-5x` TC 路由函数均无 `memset`、`memcpy` 或 `memmove` 调用。全链最大栈深为 416 B，低于 512 B 上限。
- **实机调试与部署修复**
  - `crates/honk-core/src/ebpf/real/kernel_diag.rs` 将 `SOCK_OPS::bpf_get_netns_cookie` 能力探测改为 `sockops_netns_cookie_supported()`。探测程序设置 `r0 = 1` 返回合法判定值，以 `BPF_PROG_LOAD` 的结果判断支持情况，消除启动探测在 `dmesg` 中留下的校验失败记录与对日志文本的依赖。
  - `skill/honk-android/scripts/deploy_honk_android.sh` 移除对已有 `honk/` 目录树的 `chown -R`，仅初始化缺失目录并设置本次推送文件的属主，保留已有状态库与地理数据目录权限。
- **补丁验证** `patches/honk-android.patch` 基于 `3c38c326`，涉及 148 个文件，共 35,878 行。双向 `git apply --check` 与 CI 反向校验通过。构建与实机结果见 [v1.0.21 发布记录](./CHANGELOG.md#v1021-2026-12-28)。

## 13. 上游同步、Google Bionic 动态链接与 Tokio 多核调度

### 上游同步

合入 [daeuniverse/honk `3c38c326..69b7d088`](https://github.com/daeuniverse/honk/compare/3c38c326...69b7d088) 的 15 笔提交。

- `#677` 和 `#678` 分别合入 §8 中的探活与地理数据修复。`#682` 使 Hysteria2 跳端口节点的 ID 不再随名义端口变化，已有跳端口节点的 ID 在升级时会变化一次。`#689` 修复独立 TUN 正常停止时的调试断言，并恢复运行中 TUN 故障的日志。
- UDP 批量接收复用缓冲区和系统调用描述符。WireGuard 批量处理隧道流量，按需唤醒处理任务，作用域关闭时唤醒所有等待 UDP 发送确认的任务。
- Netstack 在连续发包时复用缓冲区，减少每次只读取少量数据时的冗余 TCP 窗口更新。BBR 结合丢包、RTT 和交付速率区分随机丢包与拥塞。在支持 TSO 的独立 TUN 队列上，并发 Direct TCP 下载共享发送预算。连接槽位被复用后，仍按完整 `FlowId` 回收已中止的旧流，避免阻塞停机。

### Android 11–18 构建目标

- `build.sh` 从静态 `aarch64-unknown-linux-musl` + `jemalloc` 切换到 **Google Bionic 动态链接**（`aarch64-linux-android`，最低 API 30）。`toolchain/aarch64-linux-android-{clang,clang++,link}` 和 `toolchain/android-arm64.cmake` 封装 Android NDK r29。C++ 运行库静态链接 `libc++_static.a` 和 `libc++abi.a`。历史 musl 包装器与 `lib/` 仍供其他本地工具使用。
- Android 构建使用系统 `libc.so` 的内存分配器（通常为 Scudo），避免 `jemalloc` 在编译期绑定页大小。所有 `LOAD` 段按 16 KB（`0x4000`）对齐，兼顾 4 KB 和 16 KB 页设备。MTE 支持取决于设备硬件与系统配置。
- `honk-core`、`honk-outbound`、`honk-io`、`honk-xsk` 和 `honk-nfqueue` 按需采用 `any(target_os = "linux", target_os = "android")`。对齐 Bionic ABI，使用 `linux-raw-sys` 补齐套接字、Netlink 和 AF_XDP 定义。`libsystemd` 和 `io_uring` 仍仅用于桌面 Linux。
- `DirectUdpCandidate` 在守护进程模式下支持 `SO_MARK` 或兼容路径的 TGID 旁路，保留对网络代次和套接字保护状态的校验。BoringSSL 在 Android 上通过 `set_default_paths()` 加载系统 CA 路径，同时保留内置根证书。
- **ELF 验收** 产物为 AArch64 PIE，`Type=DYN`、`PT_INTERP=/system/bin/linker64`，启用 `BIND_NOW`、`NOW PIE` 和 `GNU_RELRO`，无 `RPATH/RUNPATH`。`DT_NEEDED` 仅含 `libc.so`、`libm.so`、`libdl.so`。219 个强导入符号均可由 NDK API 30 库解析，未检出宿主机路径。

### `tokio-rt-worker` 多核调度

- `main.rs` 移除 `.min(4)`，不再为 Android 设置固定的 worker 数量上限。仅当 `HONK_WORKER_THREADS` 为正整数时显式指定线程数，否则由 Tokio 读取 `TOKIO_WORKER_THREADS`，未设置时按 `available_parallelism()` 决定。
- Tokio `1.54.1` 使用稳定参数 `event_interval(31)`、`max_io_events_per_tick(256)` 和 `max_io_events_per_busy_tick(32)`。`thread_keep_alive(60s)` 让空闲阻塞线程可复用 60 秒。保留自适应 `global_queue_interval`、默认 `max_blocking_threads` 和默认 2 MiB 线程栈（大小为 16 KB 的 128 倍）。
- 在创建多线程池前分流短命令。`--help` 和 `--version` 由 clap 直接处理，`-t` 同步校验配置，Clash 子命令使用当前线程运行时。
- `control/cache.rs` 在无缓存数据库且无需保存订阅时跳过状态维护定时器。`dns/transport/udp_pool.rs` 在请求正常完成后省去析构时的重复加锁和查表，取消时先关闭接收端，避免在锁内唤醒已取消的任务。

### 验证结果

- **补丁** `patches/honk-android.patch` 基于 `69b7d088`，涉及 **273 个文件，共 43,849 行**。干净上游目录的正向 `git apply --check` 和仓库根目录的 `git apply --directory=src -R --check patches/honk-android.patch` 均通过。
- **构建与真机** eBPF 对象校验通过，TC 调用链最大栈深估算为 416 B（上限 512 B）。非沙箱宿主机单测零失败。OnePlus 13（Android 17，API 37）上观测到 8 个 `tokio-rt-worker` 跨 CPU 0–7 运行，切网后自动重挂。国内直连和海外代理两组并发 HTTPS 请求均为 16/16 成功。完整数据见 [2026-12-29 未发布记录](./CHANGELOG.md#unreleased-2026-12-29)。
