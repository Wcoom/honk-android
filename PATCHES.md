# honk-android：对上游 honk 的改动清单

基线：`daeuniverse/honk` `main` 分支（提交 `7b124ba0`，含 `#483` sans-io netstack / XDP+TUN 架构升级与 `honk-dns`/`honk-matcher`/`honk-io`/`honk-datapath`/`honk-netstack`/`honk-xsk` 分拆）。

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
  - 保留 `GLOBAL_FALLBACK`（`set_global_fallback`）并在启动与热重载时同步接入 `config.global.fallback_resolver`，在有界 deadline 下为 `fallback_resolver` 预留约 40% 时间预算，解决 Android 无 `/etc/resolv.conf` 时切网瞬间主上游失效导致加密 DNS 失联的问题。

## 5. Android 6.6 GKI 内核 UDP 接收跟踪与数据路径钩子全量健康校验

- `crates/honk-ebpf/src/receive_trace.rs`、`crates/honk-core/src/ebpf/real/receive_trace.rs`：
  - 新增 `RECEIVE_ACTIVE_TASK` BPF Map 与 5 个 ARM64 `#[kprobe]` / `#[kretprobe]` 回退程序（挂载 `udp_recvmsg`、`udpv6_recvmsg`、`__skb_recv_udp`）；当 Android 6.6 GKI 内核对 `fentry`/`fexit` 返回 `ENOTSUPP (524)` 时自动回退到 kprobe 路径，消除 `udp_trace_unavailable` 降级并保留完整内核 UDP 流追踪能力。
- `crates/honk-core/src/ebpf/real/bindings.rs`、`crates/honk-core/src/ebpf/real/observation.rs`：
  - 新增 `query_target_progs`（通过 `BPF_PROG_QUERY` 实时核查根 cgroup 与 `daens` netns `sk_lookup` 钩子）及 `observe_named_tc`（进入 `daens` 核查 `dae0peer` TCX 链），使 `/api/v1/datapath` 在全部钩子正常时准确上报 `state="active"`、`hooks="attached"`、`health="healthy"`。

## 6. 原生 Doona 面板全功能解锁、双 API 共存与核心在线更新

- `crates/honk-config/src/experimental.rs`、`crates/honk-core/src/native_api/{config.rs,settings.rs,store/startup.rs}`、`crates/honk-core/src/lib.rs`：
  - 新增 `NativeApiConfig::admin_authorized()`：允许仅监听本机回环且开启 `allow_anonymous_loopback: true` 的实例直接启用 `config_write: true` 与 `--store db`，在手机内置 WebView 免登录即可使用配置编辑、导入、节点/规则/订阅管理、修订历史与地理数据更新。
  - 允许守护进程 `--store db` 与本机回环 `clash_api`（`127.0.0.1:9090`）共存，同时驱动官方 BoxProxy 原生「面板」与「WebUI（Doona）」。
  - `native_api/store/startup.rs` 将 `same_data_dir` 升级为 `align_data_dir`：配置未显式声明 `global.data_dir`（仍为默认 `/var/lib/honk`）时自动采用 `--data-dir` 并同步忽略首次导入校验差异，显式配置为不同目录时仍严格拒绝，解决默认配置搭配 `-d <dir> --store db` 启动直接退出的问题。
  - `native_api/dns/cache.rs` 如实上报 `coverage.persistent`（改为读取 `state.dns.persistence().is_some()` 而非硬编码 `false`），使 Doona 准确显示 DNS 持久化缓存状态。
  - Android 平台（无 `/var/lib`）在满足管理授权时自动提升为 `ConfigStore::Db` 并默认启用常驻后台流程记录（`RecorderMode::On`）；针对官方 BoxProxy（`boxctl`）以生成的 `run/state/config/startup-config.dae`（末尾强制追加 `config_write: false`）与 `--store file` 拉起 `honk` 的行为，自动匹配同目录真实用户 `.dae` 源配置（要求前缀完全匹配且用户显式配置 `config_write: true`、通过管理授权且 `data_dir` 与 `--data-dir` 一致或为默认值）后还原源路径并提升为 `--store db`，在用户关闭 `config_write` 或启用 BoxProxy 配置改写时保持只读/文件模式零干扰。
- `crates/honk-core/src/lib.rs`（`ensure_dedicated_cgroup()`）、`crates/honk-core/src/native_api/telemetry.rs`：
  - 当 `honk-core` 运行于 Android 根 cgroup 时，自动开启 `cgroup.subtree_control` `+memory` 并迁入独立叶子 cgroup `/sys/fs/cgroup/honk`（无 cgroup v2 memory 时回退 cgroup v1 memory 挂载点），同时声明 `cgroup.limit_bytes` 使 Doona 完整显示内存板块全部指标。
- `crates/honk-core/src/native_api/{core_update.rs,types.rs}`、`crates/honk-core/src/{main.rs,native_api.rs}` 与 `webui/`：
  - 同步 `Zakkaus/doona` 主线至 `6e4aef1`（接入上游原生 `/api/v1/x-honk/runtime/mode` 出站模式切换与新版总览/小组件架构），保留 `GET/POST /api/v1/x-honk/core/update` 核心在线更新与 Doona 标准版/Lite 版核心更新卡片，并通过 [`build.sh`](./build.sh) 自动内嵌构建。

## 7. 高通蜂窝数据面旁路、直连 DNS/核验可靠性与 Android 切网修复

- `crates/honk-ebpf/src/{routing.rs,egress.rs,ingress.rs,flow.rs,contrack.rs,contrack/udp.rs}`：
  - 新增 `bpf_sock_is_honk_bypass(sk)` 检查源 socket `sk->sk_mark`（不被高通 `qcom_qos_reset_POSTROUTING` 抹除），并在 `do_tproxy_wan_egress` 前置结合 `control_plane_pid` 放行 `honk` 自身出站 TCP/UDP；
  - `do_tproxy_wan_ingress` 新增 `wan_ingress_udp_is_honk_socket()`（`#[inline(never)]`，`BPF_F_CURRENT_NETNS`）防止反向污染 `CONN_STATE_MAP`；
  - `do_tproxy_wan_egress_tcp` 与 `fast_path_decision` 对 `OUTBOUND_DIRECT && mark == 0 && (!dns || must)` 不抹除 mark 且返回 `TC_ACT_UNSPEC`；
  - 在 `ConnLifecycle` 中暴露 `is_native_direct`，对无用户态代理状态的已过期原生直连 UDP 条目重新按现行策略放行，消除 WAN/LAN 120s 空闲过期后长达 60s 的 `TC_ACT_SHOT` 丢包窗口；
  - 修复 `route.rs` `honk_normalize_process_name()` 中 `MaybeUninit::uninit().assume_init()` 未定义行为。
- `crates/honk-dns/src/cache.rs`、`crates/honk-core/src/dns/{service/name_resolution.rs,resolver.rs,upstream_pool/asis.rs,transport/doh.rs}`、`crates/honk-core/src/control/connection/routing.rs`：
  - 新增 `DnsCache::lookup_asis_ips()` 与 `DnsResolver::resolve_for_verification()`，供 `dial_mode: domain` 的 `verify_domain_reality()` 复用新鲜正缓存并回退至 `bootstrap`/`fallback`，消除 `asis` 域名的 `0ms SERVFAIL` 核验风暴；
  - `upstream_pool/asis.rs` 新增 `400ms`/`1200ms` 阶梯 UDP 重传；
  - `DohClient::spawn_h2()` 启用 `25s`/`5s` HTTP/2 PING 心跳保活，主动淘汰蜂窝 CGNAT 静默半开连接；
  - `iface_watch.rs` 的 `RTMGRP_NETWORK_MASK` 补齐 `RTMGRP_IPV4_RULE (0x80)` 与 `RTMGRP_IPV6_RULE (0x40000)`，并将 `has_link_message` 扩展为 `has_network_message`（覆盖链路、地址 `20/21`、路由 `24/25` 与策略规则 `32/33` 事件），确保 Android 5G 蜂窝 / Wi-Fi 默认网络切换即时触发 eBPF 接管核验。

## 8. 针对上游 `daeuniverse/honk` 未决 Issues 的前瞻修复

- **修复 `#569`（热重载后 `HealthHistory` 观测纪元被清零导致探活结果永不更新）**：
  - `crates/honk-core/src/control/reload/transaction.rs`：将 `plane.alive_set.invalidate_group_health_observations()` 移至 `install_health(&p.reused)`（内部调用 `sync_group_check_urls` 开启新观测纪元）之前，避免提交收尾阶段把新纪元重置为 `None`。
- **修复 `#583` / `#606`（PPPoE 重拨或手机 Wi-Fi↔5G 切网后直连 UDP DNS `UdpPool` 永久卡死在 `ENETUNREACH`）**：
  - `crates/honk-core/src/dns/transport/udp_pool.rs`：新增 `send_invalidated_socket()`，当已连接 UDP socket 的 `send()` 返回 `ENETUNREACH` / `EHOSTUNREACH` / `EADDRNOTAVAIL` / `ENETDOWN` / `EBADF` / `ENOTSOCK` / `EINVAL` / `EIO`（排除 `EMSGSIZE`）时立即调用 `self.stop(...)` 触发重建；并将 `last_activity` 刷新移至 `send()` 成功之后。
- **修复 `#605`（两个订阅提供同一节点时地理数据更新报 `dependency_validation_failed`）**：
  - `crates/honk-core/src/native_api/offline.rs`、`crates/honk-core/src/native_api/config/coordinator/geodata.rs`：离线准入在 `rebase_subscription_nodes` 之后对跨订阅重复节点执行去重（保留首个订阅副本并发出告警，与运行时 `drop_nodes_published_elsewhere` 一致，同时保留静态 `node {}` 重复校验），并在地理数据依赖校验失败时记录真实诊断码与原因。
- **修复 `#596`（启用 `nfqueue_enable: true` 运行时触发 `DirectArmed flow lost its initializer before activation` 致命退出）**：
  - `crates/honk-core/src/control/nfqueue/{cell,commit,transition,watchdog}.rs`：为 `CellState::Pending` 增加 `armed_at: Option<Instant>`，使 `ArmDirect` 提交后的激活阶段获得独立的 `HARD_HOLD_TIMEOUT` 预算（消除慢速策略求值 + `grace_barrier()` 跨过预武装截止线的悬崖）；同时修复 `expire_commit` 在看门狗/取消竞态中误对已武装流调用 `fail_armed` 引发整进程退出的问题。
- **修复 `#617`（单个节点 TLS 预检失败如非法 `pinSHA256` 阻断整个节点集与订阅发布）**：
  - `crates/honk-core/src/lib.rs`、`crates/honk-core/src/control/reload/transaction.rs`、`crates/honk-core/src/subscription.rs`：在订阅解析（`AdmissionOwner::emit`）与配置启动/文件热重载装配件前逐节点执行 `validate_connector_config`，仅丢弃存在非法 TLS 配置的单节点并输出含节点名与原因的告警（始终 fail-closed，绝不降级校验证书），保障同组/同订阅健康节点正常发布。
- **改善 `#611`（代理 DoH 偶发 `SERVFAIL` 根因可见性与 H2 长连接保活）**：
  - `crates/honk-core/src/control/dns_control.rs` 将 `SERVFAIL` WARN 日志改为 `{error:#}` 完整打印底层原因链，并配合 `dns/transport/doh.rs` 的 25s/5s HTTP/2 PING 心跳保活主动淘汰陈旧代理 H2 会话。

## 9. Android 切网会话失效修复、Linux 6.18 适配与待机功耗治理

- **Wi-Fi ↔ 5G 切网全链路会话失效与 `UdpPool` `ECONNRESET(104)` 修复**：
  - `build.sh` 启用 `socket-protect` 特性激活 `NetworkEpoch`；`control/runtime.rs` 在 `ControlCommand::NetworkChanged` 联动 `runtime_registry.invalidate_network_state()` 与 `connection_pool.clear()`，并由 `lib.rs` 将代理 DoH 建连超时下限提升至 `6s`（消除切网后 3s 死连超时、FD 滞留与节点误标 dead）。
  - `dns/transport/udp_pool.rs` 将 Android `netd` `SOCK_DESTROY` 抛出的 `ECONNRESET`/`ENOTCONN`/`EPIPE`/`ECONNREFUSED`/`EPERM` 纳入套接字失效判定，为 `receive_loop` 连续未知错误添加退避上限防空转；`dns/upstream_pool.rs` 支持回收已停止的主分片 `shards[0]`。
- **息屏待机 CPU（`-83.6%`）与无线电/闪存唤醒治理**：
  - `native_api/telemetry.rs` & `native_api/server.rs`：缓存实时 cgroup 路径并每 30s 刷新一次 eBPF `memlock`（消除 1 Hz 全量扫 `/proc/self/fdinfo/*` 及读取 2×256 KB `/proc/self/mountinfo`），无客户端且无流量时自动降频至 5s。
  - `control/runtime.rs`：`run_tcp_admission_scaler` 迁至 `spawn_blocking`，无活跃连接且处于基准预算时跳过 `/proc/self/fd` 扫描。
  - `control/packet_sniffer.rs`、`subscription/supervisor.rs`、`clash_api.rs`：空闲/无订阅/无 UI 连接时完全挂起或退出（消除 4 Hz 与 1 Hz 空转定时器）。
  - `native_api/settings.rs`：恢复 Android 默认 `RecorderMode::Auto`（仍保留 `HONK_RECORD_ALWAYS` 显式开关），避免 `DATAPATH_FLAG_TRACE_ENABLED` 24/7 常驻。
  - `dns/transport/doh.rs`、`control/reload/warm.rs`、`honk-outbound/src/alive/runner.rs`、`control/cache.rs`、`control/janitor{,.rs,/tick.rs}`、`ebpf/real/iface_watch.rs`、`main.rs`：DoH H2 空闲 90s 自动关闭、Selector 预热 60s 无流量降频、alive 恢复检测 60s 下限、SQLite 延迟样本脏检查、BPF janitor 自适应退避 `2s..10s`、netlink 对账 300s、Android 默认 4 个 Tokio worker 线程（支持 `HONK_WORKER_THREADS` 覆盖）。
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
