# Honk for Android Troubleshooting Reference

## 1. Config Store (`honk.db` vs `config.dae`)

- **Why direct edits to `config.dae` do not immediately appear in Doona**:
  - When `native_api.config_write: true` is authorized by a bearer `secret` or password login on Android, `honk` runs in `db` store mode (`$BOX/honk/data/honk.db`) to unlock Doona's revision history, config import, and live node/rule/group editing. `allow_anonymous_loopback: true` is read-only and never grants administrative writes.
  - Official BoxProxy (`boxctl`) launches `honk` with a generated wrapper (`run/state/config/startup-config.dae` appending `config_write: false`) plus `--store file`. Since `v1.0.15`, `honk-core` automatically detects this unmodified wrapper, locates the matching user `.dae` file in `$BOX/honk/`, and promotes back to `--store db` whenever the user's source config explicitly sets `config_write: true` with a bearer `secret` or password login.
  - On first startup (when `honk.db` has no stored config revision), `honk` imports `config.dae` automatically. Credential-bearing `native_api` endpoints reject anonymous requests; when migrating an existing install, update the active revision (or back up and remove `honk.db` to re-import) and verify unauthenticated API requests return `401`.
  - To re-import an updated `config.dae`: either use Doona's **Import** button in the UI, call `POST http://127.0.0.1:9527/api/v1/config/import`, or stop `honk`, remove `$BOX/honk/data/honk.db`, and start `honk` again.

## 2. Config Validation Failures (`honk -t`)

- **`routing target is not a declared group or builtin`**: In `honk`'s `.dae` parser (`groups.rs`), `group { ... }` block headers are read raw **without stripping quotes** — write bare group names like `Proxy { ... }` / `Domestic { ... }` / `AdBlock { ... }` (NOT `'Proxy' { ... }`). Single quotes are for `node` names or values inside `name('...')` / `group('...')` filters.
- **Missing geodata**: `honk` reads `geoip.dat` and `geosite.dat` from `global.data_dir` (`/data/user/0/com.boxproxy.box/files/box/honk/data`). Ensure both files exist and are mode `0644`.
- **Geodata download URLs**: Place `geosite` and `geoip` URLs under top-level `assets { geodata { ... } }` (not under `experimental.native_api`, which emits a `legacy-assets-key` deprecation warning).

## 3. Official BoxProxy (`com.boxproxy.box`) & UI Checks

- **Official BoxProxy version requirement**:
  - Use official BoxProxy `>= 26.12.14.dfd5404` (`v386`, `com.boxproxy.box`, download: <https://t.me/zero_o0/341>), which natively supports `honk` core, `ebpf` mode, `Wcoom/honk-android` in-app core updates, and Doona WebUI (`127.0.0.1:9527`).
  - If migrating from the retired `com.boxproxy.honk` fork, stop its service and delete `/data/adb/service.d/boxproxy-honk.sh` so two proxy instances never race at boot.
- **BoxProxy Home shows `停止` or wrong core**:
  - Verify `box.db` (`runtime_profile` table or `boxctl --db $BOX/box.db status`) has `core_name='honk'`, `mode='ebpf'`, `config_name='config.dae'`.
  - Ensure `$BOX/honk/config.dae` contains `experimental.clash_api.external_controller: '127.0.0.1:9090'` so BoxProxy's built-in Panel tab can connect.
  - Grant Root access to `BoxProxy` (`com.boxproxy.box`) in KernelSU / Magisk / APatch Manager so the UI can query `boxctl`.
- **BoxProxy `WebUI` fails to load Doona**:
  - Confirm `experimental.native_api.enabled: true`, `listen: '127.0.0.1:9527'`, a non-empty high-entropy `secret` (or `password_auth: true`), and `ui: 'embedded'`. Paste the token on Doona's login page; do not use `allow_anonymous_loopback: true` for writable panels.
  - Test `curl -sI http://127.0.0.1:9527/ui/` directly in root shell (must return `HTTP/1.1 200 OK`), and confirm an unauthenticated API request such as `curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:9527/api/v1/config` returns `401`.
- **Crash or permission error after reinstalling APK**:
  - Collect stacktrace via `adb shell su -c 'logcat -b crash -d'`.
  - Confirm `chown -R "$(stat -c '%u:%g' "$BOX")" "$BOX"` was run after any uninstall/reinstall (Android assigns a new app UID on fresh install).

## 4. Network, DNS, and USB Tethering Diagnostics

- **DNS `SERVFAIL` during cellular/Wi-Fi handoff**:
  - Verify both `bootstrap_resolver: '223.5.5.5:53'` and `fallback_resolver: '119.29.29.29:53'` are configured under `global`.
  - Verify your custom DoH/DoT hostnames and proxy server hostnames are routed to `bootstrap_udp` under `dns.routing.request` and `direct` under `routing` to prevent resolution loops.
  - Note: Direct UDP DNS `UdpPool` automatically stops and rebuilds sockets on `ENETUNREACH`/`EADDRNOTAVAIL`/`ENETDOWN` (`#583`/`#606`) as well as Android `netd` `SOCK_DESTROY` errors (`ECONNRESET`/`ENOTCONN`/`EPIPE`/`ECONNREFUSED`/`EPERM`, `v1.0.16`), and `ControlCommand::NetworkChanged` invalidates stale proxy/DoH sessions via `NetworkEpoch`.
- **USB Tethering (`rndis0` / `ncm0` / `usb0`) traffic accidentally hijacked**:
  - Do **NOT** set `lan_interface` to `rndis0` in `global`.
  - Keep `pname('dnsmasq') -> direct(must)` and `sip(192.168.42.0/24) -> direct(must)` at the top of `routing`.
  - Kernel eBPF `wan_egress_l3` automatically bypasses forwarded packets (`skb_ingress_ifindex != 0`).
- **Process-name (`pname`) rule not matching an Android app**:
  - eBPF captures at most **15 ASCII bytes** (`TASK_COMM_LEN - 1`): `argv[0]` basename on Linux 6.1+, thread `comm` on Linux 5.10 `compat-5x`. Shorten package names longer than 15 characters to their 15-character prefix (e.g., `com.ss.android.ugc.aweme` -> `pname('com.ss.android.')`).
  - On Linux `5.4` (`< 5.7`), cgroup `bpf_get_current_comm`/`pid_tgid` helpers are unavailable in the kernel, so `pname` capture degrades gracefully to `PnameSupport::Unavailable` — prefer domain/IP/port rules on 5.4.

## 5. Linux 5.4 / 5.10 (`compat-5x`) Specific Notes

- **Automatic `compat-5x` selection**: When the device lacks modern eBPF capabilities (`kernel_btf`, `SOCKMAP`, `SO_NETNS_COOKIE`, `freplace_trampoline`, `RINGBUF`), `honk-core` automatically loads its built-in `honk-ebpf-compat` object (`compat_5x=true`) with 10-stage `COMPAT_STAGE_PROGS` tail-calls and `COMPAT_EVENT_RING`.
- **ARM64 `< 6.1` chunked tail-call routing**: Linux 5.10 ARM64 kernels without upstream `kvcalloc` (`19f68ed6dc`) fail `BPF_PROG_LOAD` with `ENOTSUPP (524)` on monolithic `>= 8,192`-insn routing programs (`kcalloc` `order:4` page allocation failure). Since `v1.0.17`, `compat-5x` caps `pname` unrolling to `TASK_COMM_LEN` (16 bytes) and splits large policies into `1..=24` tail-called `SCHED_CLS` chunks (`3,500` insns/chunk default, automatic `960` insns/chunk `order:0` fallback on `ENOTSUPP(524)`).
- **TGID-only bypass & `daens` `xt_TPROXY`**:
  - In `compat-5x`, `dae_socket_mark=0x0` is expected — outbound control-plane sockets are tagged per-FD in `SOCKET_IDENTITY` (`BPF_MAP_TYPE_SK_STORAGE`) with `honk-core`'s TGID and bypassed in O(1) without relying on `SO_MARK` / `sk_mark`.
  - Socket dispatch inside `daens` uses `/system/bin/iptables` + `/system/bin/ip6tables` `xt_TPROXY` rules instead of `tproxy_sk_lookup` / `LISTEN_SOCKET_MAP`.
- **Expected non-fatal warnings on Linux 5.4 / 5.10**:
  - `SO_NETNS_COOKIE unavailable` (uses netns inode fallback), `SO_RCVMARK unavailable` (uses compat UDP/53 handoff path), `SO_RCVPRIORITY(82) unavailable` / `UDP receive trace unavailable` (no kernel BTF offsets), `kernel argv capture unavailable; using thread comm` (5.10), or `compat-5x: cgroup ... unsupported` (5.4). None of these block proxying.
- **Connection attribution verification (`#9`)**:
  - Since `v1.0.17`, both `/api/v1/connections` (Doona) and `/connections` (Clash API / zashboard) freeze admission-time `chain` / `rule_expression` / `chain_source` / `rule_source` on TCP, UDP, and kernel-routed connections.

## 6. Useful Runtime Inspection Commands

```bash
# Live process RSS, threads, and FD breakdown
adb shell su <<'EOF'
PID=$(cat /data/user/0/com.boxproxy.box/files/box/run/box.pid)
grep -E "VmRSS|VmHWM|Threads" /proc/$PID/status
echo "FDs=$(ls /proc/$PID/fd | wc -l)"
EOF

# Native API runtime summary & eBPF datapath health (expect active / attached / healthy)
adb shell su -c 'curl -sS http://127.0.0.1:9527/api/v1/runtime'
adb shell su -c 'curl -sS http://127.0.0.1:9527/api/v1/datapath'

# Check active WAN interface attachments in honk.log
adb shell su -c 'grep "iface_watch" /data/user/0/com.boxproxy.box/files/box/run/honk.log | tail -n 20'
```
