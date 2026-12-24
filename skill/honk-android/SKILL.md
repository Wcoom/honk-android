---
name: honk-android
description: Deploy, configure, verify, troubleshoot, and migrate existing Clash/Mihomo configs to honk-core (ARM64 eBPF transparent proxy) with official BoxProxy (com.boxproxy.box) and embedded full-feature native Doona WebUI on rooted Android (Linux 5.4+ / 5.10+ / 6.1+ / 6.6+ / 6.18+ GKI) devices via ADB. Use when the user asks to install, configure, update, migrate to, or debug honk on Android.
---

# Honk for Android Automated Deployment & Operations Skill

This skill enables an AI agent to end-to-end deploy, configure, migrate, verify, and troubleshoot **honk (`honk-core`) + official BoxProxy (`com.boxproxy.box`, which natively supports `honk` and `Wcoom/honk-android`) + embedded native Doona WebUI** on a rooted ARM64 Android device connected over ADB.

## Hard Safety Rules (MUST FOLLOW)

1. **Never flash partitions or system images** (`fastboot`, `dd` to `/dev/block/*`, boot/vendor/system edits). Operate strictly under `/data/user/0/com.boxproxy.box/files/box/`, `/data/local/tmp/`, and standard `adb install`.
2. **Never leak or commit user secrets**: Do not print, commit, or store user UUIDs, passwords, subscription URLs, private DNS tokens, or device serials into repository files, public docs, or memory stores.
3. **Use official BoxProxy (`com.boxproxy.box`)**: Official BoxProxy (`>= 26.12.14.dfd5404` / `v386`, download: <https://t.me/zero_o0/341>) natively supports `honk` core, `ebpf` mode, `honk-android` in-app core updates, and embedded Doona WebUI (`127.0.0.1:9527`). Do not push legacy custom `boxctl` binaries or `com.boxproxy.honk` packages unless the user explicitly migrates off an old install (stop any old `com.boxproxy.honk` service before starting `com.boxproxy.box`).
4. **Always clean temporary files**: Remove temporary files pushed to `/data/local/tmp/` once deployment completes.

---

## Bundle Layout (Relative to Repo / Release Root)

- `bin/honk-android-arm64` — Static `aarch64-unknown-linux-musl` `honk-core` binary built with `ebpf,rprx,clash-api,native-ui,jemalloc,socket-protect` (synced with upstream `daeuniverse/honk` `b088f031` and embedded Doona UI `Zakkaus/doona` `589b12ede`). Includes built-in dual-object eBPF (`honk-ebpf` for Linux 6.1+ / 6.6+ / 6.18+ and `honk-ebpf-compat` `compat-5x` for Linux 5.4 / 5.10 / 5.15+ with chunked `SCHED_CLS` tail-call routing, TGID-only `SOCKET_IDENTITY` bypass, and `daens` `xt_TPROXY`), dedicated leaf cgroup `/sys/fs/cgroup/honk` memory telemetry, official BoxProxy `startup-config.dae` `--store db` auto-promotion, Wi-Fi↔5G handoff session invalidation & idle power optimization, `/api/v1/connections` admission-time attribution freezing (`#9`), `/api/v1/x-honk/core/update` self-updater, native `/api/v1/x-honk/runtime/mode`, ARM64 `kprobe`/`kretprobe` UDP receive trace, full `BPF_PROG_QUERY` datapath hook verification, RFC 1035 case-insensitive DNS validation, Android UDP bootstrap retry + fallback resolver, and upstream issue fixes `#569`/`#583`/`#596`/`#605`/`#606`/`#611`/`#617`.
- **Official BoxProxy APK (`com.boxproxy.box`)** — Obtain official BoxProxy (`>= 26.12.14.dfd5404`, `v386`, `arm64-v8a`) from <https://t.me/zero_o0/341>. It natively bundles `boxctl` with `honk` + `ebpf` support and points its built-in Honk updater directly to `Wcoom/honk-android`.
- `config/config.example.dae` — Sanitized Android-ready configuration template targeting `/data/user/0/com.boxproxy.box/files/box/honk/data`.
- `skill/honk-android/scripts/deploy_honk_android.sh` — Idempotent deployment helper script (defaults to `--pkg com.boxproxy.box`).
- `skill/honk-android/references/troubleshooting.md` — Diagnostic cookbook and Android Linux 5.4+ / 5.10+ / GKI 6.1+ / 6.6+ / 6.18+ runtime reference.

---

## Step-by-Step Agent Workflow

### Phase 1: Preflight Environment Check

Run a single shell check to verify device readiness before making any changes:

```bash
adb get-state
adb shell su <<'EOF'
echo "arch=$(uname -m)"
echo "kernel=$(uname -r)"
echo "uid=$(id -u)"
mount | grep -m1 cgroup2 || echo "NO_CGROUP2"
ls -d /sys/fs/bpf || echo "NO_BPF_FS"
pm list packages | grep boxproxy || echo "NO_BOXPROXY_INSTALLED"
EOF
```

**Gate checks:**
- `arch` MUST be `aarch64`.
- `kernel` MUST be Linux **`5.4` or newer** (warn and stop if `< 5.4`):
  - `6.6+` (including `6.18+`): modern eBPF (`BTF_FUNC_GLOBAL` + `freplace` + `sk_lookup` + native TCX).
  - `6.1–6.5`: modern eBPF with automatic Netlink `clsact`/`cls_bpf` fallback.
  - `5.4–5.15` (or kernels lacking `/sys/kernel/btf/vmlinux`, `SOCKMAP`, or `freplace`): automatically selects built-in `compat-5x` eBPF (10-stage tail-call pipeline + chunked `SCHED_CLS` tail-call routing avoiding ARM64 `< 6.1` `kcalloc` `ENOTSUPP(524)` + TGID-only `SOCKET_IDENTITY` bypass + `daens` IPv4/IPv6 `xt_TPROXY`). Ensure `/system/bin/iptables` and `/system/bin/ip6tables` are present for `xt_TPROXY`.
- `uid` MUST be `0` (`su` root works).

### Phase 2: Install Official BoxProxy (`com.boxproxy.box`)

1. Install official BoxProxy (`>= 26.12.14.dfd5404` / `v386`, from <https://t.me/zero_o0/341>):
   ```bash
   adb install -r /path/to/BoxProxy-26.12.14.dfd5404-arm64-v8a.apk
   ```
2. Launch once so it initializes `/data/user/0/com.boxproxy.box/files/box` and unpacks official `boxctl`:
   ```bash
   adb shell monkey -p com.boxproxy.box -c android.intent.category.LAUNCHER 1
   ```
   Prompt the user to grant Root permission to **`BoxProxy`** in KernelSU / Magisk / APatch if not yet granted.
3. (Optional migration) If the user previously ran the deprecated `com.boxproxy.honk` fork, stop its service and remove `/data/adb/service.d/boxproxy-honk.sh` so two transparent proxies never conflict.

### Phase 3: Prepare `config.dae` & Geodata

1. **Locate or build `config.dae`**:
   - If the user wants to migrate from an existing Mihomo/Clash YAML (e.g. from `/data/user/0/com.boxproxy.box/files/box/mihomo/config.yaml`), translate proxies/groups/rules into `config.dae` syntax using `config/config.example.dae` as the structural template:
     - `global`: `tproxy_port: 12345`, `wan_interface: auto`, `auto_config_kernel_parameter: true`, `dial_mode: domain++`, `nfqueue_enable: false`, `tcp_check_url: 'https://cp.cloudflare.com/generate_204', 'http://connectivitycheck.platform.hicloud.com/generate_204'` (HTTPS first to enable Score QUIC probing), `bootstrap_resolver: '223.5.5.5:53'`, `fallback_resolver: '119.29.29.29:53'`, `data_dir: '/data/user/0/com.boxproxy.box/files/box/honk/data'`, `preconnect_node_count: 2`, `udp_warm_node_count: 2`.
     - `dns`: add any custom DoH (`https://...`), DoH3 (`h3://...`), or DoT (`tls://...:853`) upstreams, and route their own parent domains (plus proxy server domains) to `bootstrap_udp` to prevent bootstrap loops.
     - `routing`:
       - Keep `pname('dnsmasq') -> direct(must)` and `sip(192.168.42.0/24) -> direct(must)` at the top to avoid hijacking Android USB tethering (`rndis0`/`ncm0`/`usb0`).
       - Keep `dip(geoip:private, 100.64.0.0/10, 224.0.0.0/4, 255.255.255.255/32) && !dport(53) -> direct(must)` (excluding port 53 so `honk` DNS interception remains active).
       - Truncate all `pname(...)` process-name matchers to **15 ASCII bytes max** (`TASK_COMM_LEN - 1`; `argv[0]` basename on Linux 6.1+, thread `comm` on Linux 5.10 `compat-5x`; on Linux 5.4 `pname` capture degrades gracefully to unavailable so do not rely solely on `pname(...)` for critical rules on 5.4).
       - Place `domain(...)` rules BEFORE `dip(geoip:...)` rules so `domain++` sniffing wins over shared CDN IPs.
     - `experimental`:
       - `clash_api { external_controller: '127.0.0.1:9090' secret: '' default_mode: Rule }` (powers BoxProxy's built-in Panel tab).
       - `native_api { enabled: true listen: '127.0.0.1:9527' secret: '<32+ byte random token>' config_write: true ui: 'embedded' }` (powers BoxProxy's WebUI -> full-feature native Doona panel; generate the token locally with e.g. `openssl rand -hex 32`, paste it once on Doona's login page, and never commit it. Anonymous loopback is only a restricted read-only listener: it cannot be combined with `config_write: true`, and configuration/sources/export, nodes/share-link and provider endpoints require authentication even when it is enabled).
       - `cache_file { enabled: true store_dns: true }`.
     - `assets`:
       - `geodata { geosite: 'https://raw.githubusercontent.com/Wcoom/honk-rules-dat/release/geosite.dat' geoip: 'https://raw.githubusercontent.com/Wcoom/honk-rules-dat/release/geoip.dat' route: 总模式 auto_update: true cron: '20 4,16 * * *' checksum: true }` (note: `honk` intentionally does not follow HTTP 302 redirects, so use `raw.githubusercontent.com/.../release/...` direct HTTP 200 URLs rather than GitHub `/releases/download/...`; Android `honk` evaluates cron in UTC so `20 4,16 * * *` equals 12:20 / 00:20 CST).
2. **Locate `geoip.dat` & `geosite.dat`**:
   - Download the matching 7-source merged geodata files from `https://raw.githubusercontent.com/Wcoom/honk-rules-dat/release/{geosite,geoip}.dat` (required for `merged-*` rules in `config/config.example.dae`), or copy existing compatible files into `/data/user/0/com.boxproxy.box/files/box/honk/data/`.

### Phase 4: Deploy & Start `honk`

> **从 v1.0.17 或更早版本升级时**：首次启动会将状态库升级至 v5。停服后在设备私有目录备份原核心和整个 `honk/data/state/`，保留属主和权限；回退时必须先停服，再同时恢复两者。不得将状态库传出设备。

You can either download `honk-android-arm64` directly inside official BoxProxy (**工具 → 更新核心 → Honk**), or push and configure everything via the bundled helper script:

```bash
bash skill/honk-android/scripts/deploy_honk_android.sh \
  --honk bin/honk-android-arm64 \
  --config /path/to/config.dae \
  --geoip /path/to/geoip.dat \
  --geosite /path/to/geosite.dat \
  --configure-db \
  --boot-autostart \
  --start
```

> Pass `--boot-autostart` (or toggle **设置 → 开机自启** inside official `BoxProxy`) to install `/data/adb/service.d/boxproxy-box.sh`.

### Phase 5: Automated End-to-End Verification

ALWAYS run this verification suite after deployment and report only directly observed results:

```bash
adb shell su <<'EOF'
BOX=/data/user/0/com.boxproxy.box/files/box
echo "=== 1. SERVICE STATUS ==="
"$BOX/bin/boxctl" --db "$BOX/box.db" status
echo "=== 2. CLASH API (127.0.0.1:9090) ==="
curl -sS --max-time 3 http://127.0.0.1:9090/version && echo ""
echo "=== 3. NATIVE DOONA WEBUI & DATAPATH (127.0.0.1:9527) ==="
curl -sI --max-time 3 http://127.0.0.1:9527/ui/ | head -n 5
curl -sS --max-time 3 http://127.0.0.1:9527/api/v1/datapath && echo ""
echo "=== 4. TRAFFIC & MIXED-CASE DNS CHECK ==="
curl -sS --max-time 8 -o /dev/null -w "cn_direct=%{http_code} %{time_total}s\n" https://WWW.BaiDu.COM
curl -sS --max-time 8 -o /dev/null -w "proxy_foreign=%{http_code} %{time_total}s\n" https://WWW.GooGle.COM/generate_204
echo "=== 5. LOG HEALTH AUDIT ==="
echo "errors=$(grep -c ' ERROR ' "$BOX/run/honk.log" || true) warns=$(grep -c ' WARN ' "$BOX/run/honk.log" || true)"
grep -E "Bootstrap|Fallback|clash API|native API|WARN|ERROR" "$BOX/run/honk.log" | tail -n 20
EOF
```

**Pass Criteria:**
- `boxctl status` reports `honk` running in `ebpf` mode.
- `127.0.0.1:9090/version` returns `{"meta":true,"premium":true,"version":"honk ..."}`.
- `127.0.0.1:9527/ui/` returns `HTTP/1.1 200 OK`; on Linux `6.1+`, `/api/v1/datapath` reports `"state":"active"`, `"hooks":"attached"`, `"health":"healthy"` (and `/api/v1/capabilities` reports `"store":"db"` + `"writable":true` when user config sets `config_write: true`).
- `cn_direct=200` and `proxy_foreign=204`.
- `errors=0`, and BOTH `Bootstrap resolver:` and `Fallback bootstrap resolver:` appear in `honk.log`.
  - On Linux `6.1+`: expect `warns=0`.
  - On Linux `5.4 / 5.10` (`compat-5x`): expect `honk-core is running.` and `installed compat-5x tail-call routing chain` (or single-chunk publish); benign compatibility warnings (`SO_NETNS_COOKIE`, `SO_RCVMARK`, `SO_RCVPRIORITY` / `UDP receive trace unavailable`, `kernel argv capture unavailable` on 5.10, or `cgroup ... unsupported` on 5.4) are expected and non-fatal.
