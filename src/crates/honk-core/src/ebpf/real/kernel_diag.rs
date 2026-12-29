//! Comprehensive Linux 5.x kernel & eBPF diagnostic suite for the forced-debug branch.
//!
//! Runs non-destructive, isolated probes before and during eBPF startup so a single
//! run on a Linux 5.x device (e.g. Android GKI 5.4 / 5.10 / 5.15) produces complete
//! ground-truth evidence across kernel config, mounts, BTF, sockets, netlink,
//! BPF syscall primitives, helper availability, every map and program in `honk-ebpf`,
//! and live `freplace` (`BPF_PROG_TYPE_EXT`) verification.

use std::collections::BTreeMap;
use std::ffi::{CStr, c_long};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::Instant;

#[cfg(target_arch = "aarch64")]
use aya::programs::KProbe;
use aya::programs::{
    CgroupSock, CgroupSockAddr, FEntry, FExit, SchedClassifier, SkLookup, SockOps,
};
use aya::{EbpfLoader, VerifierLogLevel};
use aya_obj::generated::{
    BPF_ALU64, BPF_CALL, BPF_EXIT, BPF_F_LOCK, BPF_F_MMAPABLE, BPF_F_NO_PREALLOC, BPF_JMP, BPF_K,
    BPF_MOV, bpf_attach_type, bpf_attr, bpf_cmd, bpf_func_id, bpf_func_info, bpf_insn,
    bpf_map_type, bpf_prog_info, bpf_prog_type,
};
use honk_ebpf_common::{DaeParam, RoutingPolicyDescriptor};
use tracing::{debug, info, warn};

use super::super::common::{btf, syscall::bpf_syscall};
use super::{detect_cgroup_path, kernel_version, process_name, receive_trace, routing};

const PROBE_LOG_BUF_SIZE: usize = 16 * 1024;
const FULL_LOG_BUF_SIZE: usize = 1 << 20;
const CHUNK_LINE_LIMIT: usize = 3200;

/// Log potentially huge multi-line verifier output in safe chunks so neither
/// Android logcat (~4 KiB line limit) nor BoxProxy truncates the diagnostics.
pub(crate) fn log_verifier_chunks(tag: &str, subject: &str, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        warn!("[K5X-DIAG] [{tag}] {subject}: <empty verifier log>");
        return;
    }
    let total_bytes = trimmed.len();
    let total_lines = trimmed.lines().count();
    warn!(
        "[K5X-DIAG] [{tag}] BEGIN VERIFIER LOG subject={subject} bytes={total_bytes} lines={total_lines}"
    );
    let mut chunk = String::with_capacity(CHUNK_LINE_LIMIT + 256);
    let mut chunk_idx = 0usize;
    for line in trimmed.lines() {
        if !chunk.is_empty() && chunk.len() + line.len() + 1 > CHUNK_LINE_LIMIT {
            chunk_idx += 1;
            warn!(
                "[K5X-DIAG] [{tag}] {subject} [chunk #{chunk_idx}]:\n{}",
                chunk
            );
            chunk.clear();
        }
        if !chunk.is_empty() {
            chunk.push('\n');
        }
        chunk.push_str(line);
    }
    if !chunk.is_empty() {
        chunk_idx += 1;
        warn!(
            "[K5X-DIAG] [{tag}] {subject} [chunk #{chunk_idx}]:\n{}",
            chunk
        );
    }
    warn!("[K5X-DIAG] [{tag}] END VERIFIER LOG subject={subject}");
}

fn errno_name(code: i32) -> &'static str {
    match code {
        libc::EPERM => "EPERM",
        libc::ENOENT => "ENOENT",
        libc::ESRCH => "ESRCH",
        libc::EIO => "EIO",
        libc::E2BIG => "E2BIG",
        libc::EBADF => "EBADF",
        libc::EAGAIN => "EAGAIN",
        libc::ENOMEM => "ENOMEM",
        libc::EACCES => "EACCES",
        libc::EFAULT => "EFAULT",
        libc::EBUSY => "EBUSY",
        libc::EEXIST => "EEXIST",
        libc::ENODEV => "ENODEV",
        libc::EINVAL => "EINVAL",
        libc::ENOSPC => "ENOSPC",
        libc::ENOSYS => "ENOSYS",
        libc::EOPNOTSUPP => "EOPNOTSUPP",
        libc::ENOPROTOOPT => "ENOPROTOOPT",
        libc::EAFNOSUPPORT => "EAFNOSUPPORT",
        524 => "ENOTSUPP(524)",
        _ => "ERRNO",
    }
}

fn fmt_errno(code: i32) -> String {
    let io_err = io::Error::from_raw_os_error(code);
    format!("errno={code} ({}, {io_err})", errno_name(code))
}

fn read_trimmed(path: &str) -> String {
    match std::fs::read_to_string(path) {
        Ok(s) => s.trim().replace('\0', ""),
        Err(e) => format!("<unreadable: {e}>"),
    }
}

fn raw_bpf_fd(cmd: bpf_cmd, attr: &mut bpf_attr) -> Result<OwnedFd, i32> {
    match unsafe { bpf_syscall(cmd as c_long, attr) } {
        Ok(fd) => Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }),
        Err(err) => Err(err as i32),
    }
}

fn raw_bpf_unit(cmd: bpf_cmd, attr: &mut bpf_attr) -> Result<i64, i32> {
    match unsafe { bpf_syscall(cmd as c_long, attr) } {
        Ok(ret) => Ok(ret as i64),
        Err(err) => Err(err as i32),
    }
}

fn cstr_from_buf(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn insn(code: u8, dst_reg: u8, src_reg: u8, off: i16, imm: i32) -> bpf_insn {
    let mut raw: bpf_insn = unsafe { core::mem::zeroed() };
    raw.code = code;
    raw.set_dst_reg(dst_reg);
    raw.set_src_reg(src_reg);
    raw.off = off;
    raw.imm = imm;
    raw
}

fn mov64_imm(dst: u8, imm: i32) -> bpf_insn {
    insn((BPF_ALU64 | BPF_MOV | BPF_K) as u8, dst, 0, 0, imm)
}

fn call_helper(func_id: bpf_func_id) -> bpf_insn {
    insn((BPF_JMP | BPF_CALL) as u8, 0, 0, 0, func_id as i32)
}

fn exit_insn() -> bpf_insn {
    insn((BPF_JMP | BPF_EXIT) as u8, 0, 0, 0, 0)
}

fn prog_info_from_fd(fd: RawFd) -> Result<bpf_prog_info, i32> {
    let mut info: bpf_prog_info = unsafe { core::mem::zeroed() };
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.info.bpf_fd = fd as u32;
    attr.info.info_len = size_of::<bpf_prog_info>() as u32;
    attr.info.info = (&mut info as *mut bpf_prog_info) as u64;
    raw_bpf_unit(bpf_cmd::BPF_OBJ_GET_INFO_BY_FD, &mut attr)?;
    Ok(info)
}

/// Entry point invoked at the start of eBPF backend startup.
/// Fast runtime capability probe deciding whether this kernel requires the
/// `compat-5x` datapath (`honk-ebpf-compat` + tail-call routing + `daens`
/// `xt_TPROXY` + spin-locked compat event ring) instead of the modern 6.1+
/// path (`honk-ebpf` + `freplace` + `SOCKMAP` + `RINGBUF` + kernel BTF).
///
/// Raises `RLIMIT_MEMLOCK` first so Linux < 5.11 kernels do not reject probes
/// under Android's default 8 MiB memlock ceiling.
pub(crate) fn probe_should_use_compat_5x() -> (bool, String) {
    super::attach::raise_memlock_rlimit();

    if std::env::var_os("HONK_COMPAT_5X").is_some_and(|v| v != "0" && !v.is_empty()) {
        return (true, "HONK_COMPAT_5X env override".to_string());
    }

    let mut missing: Vec<&'static str> = Vec::new();

    // 1. Kernel BTF (/sys/kernel/btf/vmlinux or HONK_VMLINUX_BTF). Only
    // inspect the fixed header here. The full blob is loaded once by
    // `RealEbpfBackend::load` after object selection.
    if !btf::kernel_btf_header_is_valid() {
        missing.push("kernel_btf");
    }

    // 2. BPF_MAP_TYPE_SOCKMAP
    {
        let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
        attr.__bindgen_anon_1.map_type = bpf_map_type::BPF_MAP_TYPE_SOCKMAP as u32;
        attr.__bindgen_anon_1.key_size = 4;
        attr.__bindgen_anon_1.value_size = 4;
        attr.__bindgen_anon_1.max_entries = 4;
        if raw_bpf_fd(bpf_cmd::BPF_MAP_CREATE, &mut attr).is_err() {
            missing.push("SOCKMAP");
        }
    }

    // 3. BPF_MAP_TYPE_RINGBUF
    {
        let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
        attr.__bindgen_anon_1.map_type = bpf_map_type::BPF_MAP_TYPE_RINGBUF as u32;
        attr.__bindgen_anon_1.key_size = 0;
        attr.__bindgen_anon_1.value_size = 0;
        attr.__bindgen_anon_1.max_entries = 4096;
        if raw_bpf_fd(bpf_cmd::BPF_MAP_CREATE, &mut attr).is_err() {
            missing.push("RINGBUF");
        }
    }

    // 4. SO_NETNS_COOKIE (5.14+)
    let so_netns_cookie_ok =
        socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)
            .ok()
            .and_then(|s| honk_xsk::rtnl::netns_cookie(s.as_fd()).ok())
            .is_some();
    if !so_netns_cookie_ok {
        missing.push("SO_NETNS_COOKIE");
    }

    // 5. SOCK_OPS::bpf_get_netns_cookie (5.15+)
    if !sockops_netns_cookie_supported() {
        missing.push("SOCK_OPS:bpf_get_netns_cookie");
    }

    // 6. Synthetic freplace BPF_LINK_CREATE(EXT) (requires ARM64 BPF trampoline)
    if !synthetic_freplace_supported_quiet() {
        missing.push("freplace_trampoline");
    }

    if missing.is_empty() {
        (
            false,
            "all modern capabilities verified (BTF + SOCKMAP + RINGBUF + freplace + netns_cookie)"
                .to_string(),
        )
    } else {
        (
            true,
            format!("missing modern capabilities: {}", missing.join(", ")),
        )
    }
}

fn sockops_netns_cookie_supported() -> bool {
    // R1 already holds the sock_ops context. Discard the cookie so the
    // program returns a value allowed by the SOCK_OPS verifier.
    let insns = [
        call_helper(bpf_func_id::BPF_FUNC_get_netns_cookie),
        mov64_imm(0, 1),
        exit_insn(),
    ];
    let license = b"GPL\0";
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_3.prog_type = bpf_prog_type::BPF_PROG_TYPE_SOCK_OPS as u32;
    attr.__bindgen_anon_3.expected_attach_type = bpf_attach_type::BPF_CGROUP_SOCK_OPS as u32;
    attr.__bindgen_anon_3.insn_cnt = insns.len() as u32;
    attr.__bindgen_anon_3.insns = insns.as_ptr() as u64;
    attr.__bindgen_anon_3.license = license.as_ptr() as u64;
    raw_bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr).is_ok()
}

fn synthetic_freplace_supported_quiet() -> bool {
    let btf_bytes = synthetic_freplace_btf();
    let Ok(btf_fd) = load_raw_btf_logged(&btf_bytes) else {
        return false;
    };
    let target_insns = [
        insn((BPF_JMP | BPF_CALL) as u8, 0, 1, 0, 1),
        exit_insn(),
        mov64_imm(0, 0),
        exit_insn(),
    ];
    let target_funcs = [
        bpf_func_info {
            insn_off: 0,
            type_id: 4,
        },
        bpf_func_info {
            insn_off: 2,
            type_id: 6,
        },
    ];
    let license = b"GPL\0";
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_3.prog_type = bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS as u32;
    attr.__bindgen_anon_3.insn_cnt = target_insns.len() as u32;
    attr.__bindgen_anon_3.insns = target_insns.as_ptr() as u64;
    attr.__bindgen_anon_3.license = license.as_ptr() as u64;
    attr.__bindgen_anon_3.prog_btf_fd = btf_fd.as_raw_fd() as u32;
    attr.__bindgen_anon_3.func_info_rec_size = size_of::<bpf_func_info>() as u32;
    attr.__bindgen_anon_3.func_info = target_funcs.as_ptr() as u64;
    attr.__bindgen_anon_3.func_info_cnt = target_funcs.len() as u32;
    let Ok(target_fd) = raw_bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr) else {
        return false;
    };
    let ext_insns = [mov64_imm(0, 1), exit_insn()];
    let ext_funcs = [bpf_func_info {
        insn_off: 0,
        type_id: 6,
    }];
    let mut eattr: bpf_attr = unsafe { core::mem::zeroed() };
    eattr.__bindgen_anon_3.prog_type = bpf_prog_type::BPF_PROG_TYPE_EXT as u32;
    eattr.__bindgen_anon_3.insn_cnt = ext_insns.len() as u32;
    eattr.__bindgen_anon_3.insns = ext_insns.as_ptr() as u64;
    eattr.__bindgen_anon_3.license = license.as_ptr() as u64;
    eattr.__bindgen_anon_3.prog_btf_fd = btf_fd.as_raw_fd() as u32;
    eattr.__bindgen_anon_3.func_info_rec_size = size_of::<bpf_func_info>() as u32;
    eattr.__bindgen_anon_3.func_info = ext_funcs.as_ptr() as u64;
    eattr.__bindgen_anon_3.func_info_cnt = ext_funcs.len() as u32;
    eattr.__bindgen_anon_3.attach_btf_id = 6;
    eattr.__bindgen_anon_3.__bindgen_anon_1.attach_prog_fd = target_fd.as_raw_fd() as u32;
    let Ok(ext_fd) = raw_bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut eattr) else {
        return false;
    };
    let mut lattr: bpf_attr = unsafe { core::mem::zeroed() };
    lattr.link_create.__bindgen_anon_1.prog_fd = ext_fd.as_raw_fd() as u32;
    lattr.link_create.__bindgen_anon_2.target_fd = target_fd.as_raw_fd() as u32;
    lattr.link_create.__bindgen_anon_3.target_btf_id = 6;
    raw_bpf_fd(bpf_cmd::BPF_LINK_CREATE, &mut lattr).is_ok()
}

pub(crate) fn run_full_kernel_5x_report(obj: &[u8], pin_root: &Path) {
    if std::env::var_os("HONK_5X_SKIP_AUDIT").is_some() {
        info!("[K5X-DIAG] HONK_5X_SKIP_AUDIT is set; skipping preflight 5.x kernel audit");
        return;
    }
    let started = Instant::now();
    info!("================================================================================");
    info!("[K5X-DIAG] BEGIN FULL LINUX 5.x KERNEL & eBPF DIAGNOSTIC REPORT");
    info!("================================================================================");

    section_a_system_and_limits();
    section_b_kernel_config();
    let kernel_btf_loaded = section_c_mounts_btf_and_cgroup(pin_root);
    section_d_network_and_sockets();
    section_e_bpf_syscall_matrix();
    section_f_honk_ebpf_object_audit(obj, kernel_btf_loaded.as_ref());

    info!("================================================================================");
    info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "[K5X-DIAG] END FULL LINUX 5.x KERNEL & eBPF DIAGNOSTIC REPORT"
    );
    info!("================================================================================");
}

fn section_a_system_and_limits() {
    info!("[K5X-DIAG] --- Section A: System, Kernel, Privileges, SELinux, Rlimits & Sysctls ---");
    let mut uts: libc::utsname = unsafe { core::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } == 0 {
        let to_str = |arr: &[libc::c_char]| -> String {
            unsafe { CStr::from_ptr(arr.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        };
        info!(
            sysname = %to_str(&uts.sysname),
            release = %to_str(&uts.release),
            version = %to_str(&uts.version),
            machine = %to_str(&uts.machine),
            "[K5X-DIAG] uname"
        );
    } else {
        warn!(error = %io::Error::last_os_error(), "[K5X-DIAG] uname failed");
    }

    info!(
        proc_version = %read_trimmed("/proc/version"),
        parsed_kernel_version = ?kernel_version(),
        arch = std::env::consts::ARCH,
        os = std::env::consts::OS,
        is_android_runtime = super::attach::is_android_runtime(),
        "[K5X-DIAG] kernel version & runtime"
    );

    let uid = unsafe { libc::getuid() };
    let euid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getgid() };
    let egid = unsafe { libc::getegid() };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let nprocs_onln = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    let nprocs_conf = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
    info!(
        pid = std::process::id(),
        uid,
        euid,
        gid,
        egid,
        page_size,
        nprocs_onln,
        nprocs_conf,
        "[K5X-DIAG] process identity & CPU/page topology"
    );

    // Non-PII Android OS properties (only OS/SDK/ABI/platform).
    if let Ok(props) = std::fs::read_to_string("/system/build.prop") {
        let mut interesting = Vec::new();
        for line in props.lines() {
            for key in [
                "ro.build.version.release=",
                "ro.build.version.sdk=",
                "ro.build.version.security_patch=",
                "ro.product.cpu.abi=",
                "ro.board.platform=",
            ] {
                if line.starts_with(key) {
                    interesting.push(line.trim().to_owned());
                }
            }
        }
        if !interesting.is_empty() {
            info!(android_props = ?interesting, "[K5X-DIAG] /system/build.prop summary");
        }
    }

    // Capabilities & seccomp from /proc/self/status
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        let mut caps = Vec::new();
        for line in status.lines() {
            if line.starts_with("Cap")
                || line.starts_with("NoNewPrivs")
                || line.starts_with("Seccomp")
                || line.starts_with("Uid:")
                || line.starts_with("Gid:")
            {
                caps.push(line.trim().to_owned());
            }
        }
        info!(status_fields = ?caps, "[K5X-DIAG] /proc/self/status privileges");
    }

    info!(
        selinux_enforce = %read_trimmed("/sys/fs/selinux/enforce"),
        selinux_context = %read_trimmed("/proc/self/attr/current"),
        "[K5X-DIAG] SELinux state"
    );

    // RLIMIT_MEMLOCK is critical on Linux < 5.11 (where BPF memory is accounted
    // against RLIMIT_MEMLOCK rather than cgroup memcg). Inspect & raise proactively.
    let mut memlock: libc::rlimit = unsafe { core::mem::zeroed() };
    if unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut memlock) } == 0 {
        info!(
            cur = memlock.rlim_cur,
            max = memlock.rlim_max,
            "[K5X-DIAG] RLIMIT_MEMLOCK before raise"
        );
        if memlock.rlim_cur != libc::RLIM_INFINITY || memlock.rlim_max != libc::RLIM_INFINITY {
            let unlimited = libc::rlimit {
                rlim_cur: libc::RLIM_INFINITY,
                rlim_max: libc::RLIM_INFINITY,
            };
            let rc = unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &unlimited) };
            if rc == 0 {
                info!(
                    "[K5X-DIAG] raised RLIMIT_MEMLOCK to RLIM_INFINITY (important for Linux < 5.11)"
                );
            } else {
                warn!(
                    error = %io::Error::last_os_error(),
                    "[K5X-DIAG] failed to raise RLIMIT_MEMLOCK to RLIM_INFINITY"
                );
            }
        }
    } else {
        warn!(error = %io::Error::last_os_error(), "[K5X-DIAG] getrlimit(RLIMIT_MEMLOCK) failed");
    }

    let mut nofile: libc::rlimit = unsafe { core::mem::zeroed() };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile) } == 0 {
        info!(
            cur = nofile.rlim_cur,
            max = nofile.rlim_max,
            "[K5X-DIAG] RLIMIT_NOFILE"
        );
    }

    for path in [
        "/proc/sys/net/core/bpf_jit_enable",
        "/proc/sys/net/core/bpf_jit_harden",
        "/proc/sys/net/core/bpf_jit_kallsyms",
        "/proc/sys/kernel/unprivileged_bpf_disabled",
        "/proc/sys/kernel/kptr_restrict",
        "/proc/sys/net/ipv4/ip_forward",
        "/proc/sys/net/ipv4/tcp_syncookies",
        "/proc/sys/net/ipv4/tcp_migrate_req",
        "/proc/sys/net/ipv4/tcp_fastopen",
        "/proc/sys/net/ipv6/conf/all/disable_ipv6",
        "/proc/sys/net/ipv6/conf/all/forwarding",
    ] {
        info!(sysctl = path, value = %read_trimmed(path), "[K5X-DIAG] sysctl");
    }
}

fn read_kernel_config_text() -> Option<(String, String)> {
    // 1. /proc/config.gz (standard on Android GKI kernels)
    if let Ok(gz_bytes) = std::fs::read("/proc/config.gz") {
        #[cfg(feature = "native-ui")]
        {
            use std::io::Read as _;
            let mut decoder = flate2::read::GzDecoder::new(gz_bytes.as_slice());
            let mut text = String::new();
            if decoder.read_to_string(&mut text).is_ok() && !text.is_empty() {
                return Some(("/proc/config.gz (flate2)".to_owned(), text));
            }
        }
        // Fallback when compiled without flate2 (e.g. unit test / non-native-ui build).
        let _ = gz_bytes;
        for (bin, args) in [
            ("zcat", &["/proc/config.gz"][..]),
            ("gzip", &["-dc", "/proc/config.gz"][..]),
            ("toybox", &["zcat", "/proc/config.gz"][..]),
        ] {
            if let Ok(out) = std::process::Command::new(bin).args(args).output()
                && out.status.success()
                && !out.stdout.is_empty()
            {
                return Some((
                    format!("/proc/config.gz ({bin})"),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                ));
            }
        }
    }
    // 2. /boot/config-<release>
    let mut uts: libc::utsname = unsafe { core::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } == 0 {
        let release = unsafe { CStr::from_ptr(uts.release.as_ptr()) }.to_string_lossy();
        let boot_path = format!("/boot/config-{release}");
        if let Ok(text) = std::fs::read_to_string(&boot_path) {
            return Some((boot_path, text));
        }
    }
    None
}

fn section_b_kernel_config() {
    info!("[K5X-DIAG] --- Section B: Kernel Kconfig (BPF / TC / Netfilter / Cgroup / Tracing) ---");
    let Some((source, text)) = read_kernel_config_text() else {
        warn!(
            "[K5X-DIAG] kernel config unavailable (/proc/config.gz and /boot/config-* unreadable)"
        );
        return;
    };
    const INTERESTING_CONFIGS: &[&str] = &[
        "CONFIG_BPF",
        "CONFIG_BPF_SYSCALL",
        "CONFIG_BPF_JIT",
        "CONFIG_BPF_JIT_ALWAYS_ON",
        "CONFIG_BPF_JIT_DEFAULT_ON",
        "CONFIG_BPF_UNPRIV_DEFAULT_OFF",
        "CONFIG_BPF_EVENTS",
        "CONFIG_BPF_STREAM_PARSER",
        "CONFIG_DEBUG_INFO_BTF",
        "CONFIG_DEBUG_INFO_BTF_MODULES",
        "CONFIG_PAHOLE_HAS_SPLIT_BTF",
        "CONFIG_CGROUP_BPF",
        "CONFIG_SOCK_CGROUP_DATA",
        "CONFIG_CGROUPS",
        "CONFIG_MEMCG",
        "CONFIG_NET_NS",
        "CONFIG_NET_CLS",
        "CONFIG_NET_CLS_BPF",
        "CONFIG_NET_CLS_ACT",
        "CONFIG_NET_SCH_INGRESS",
        "CONFIG_NET_ACT_BPF",
        "CONFIG_NET_ACT_MIRRED",
        "CONFIG_NETKIT",
        "CONFIG_VETH",
        "CONFIG_TUN",
        "CONFIG_XDP_SOCKETS",
        "CONFIG_IPV6",
        "CONFIG_IP_ADVANCED_ROUTER",
        "CONFIG_IP_MULTIPLE_TABLES",
        "CONFIG_IPV6_MULTIPLE_TABLES",
        "CONFIG_NETFILTER",
        "CONFIG_NETFILTER_NETLINK_QUEUE",
        "CONFIG_NETFILTER_XT_MATCH_SOCKET",
        "CONFIG_NETFILTER_XT_TARGET_TPROXY",
        "CONFIG_NF_SOCKET_IPV4",
        "CONFIG_NF_SOCKET_IPV6",
        "CONFIG_NF_TPROXY_IPV4",
        "CONFIG_NF_TPROXY_IPV6",
        "CONFIG_NFT_QUEUE",
        "CONFIG_KPROBES",
        "CONFIG_KRETPROBES",
        "CONFIG_FTRACE",
        "CONFIG_FUNCTION_TRACER",
        "CONFIG_DYNAMIC_FTRACE",
        "CONFIG_DYNAMIC_FTRACE_WITH_DIRECT_CALLS",
        "CONFIG_HAVE_DYNAMIC_FTRACE_WITH_DIRECT_CALLS",
        "CONFIG_ARCH_SUPPORTS_BPF_TRAMPOLINE",
        "CONFIG_SECURITY_SELINUX",
        "CONFIG_ANDROID_GKI",
    ];
    let mut found: BTreeMap<&str, String> = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        for &key in INTERESTING_CONFIGS {
            if let Some(val) = trimmed
                .strip_prefix(key)
                .and_then(|rest| rest.strip_prefix('='))
            {
                found.insert(key, val.to_owned());
            } else if trimmed.starts_with("# ")
                && trimmed.ends_with(" is not set")
                && trimmed[2..trimmed.len() - " is not set".len()] == *key
            {
                found.insert(key, "not_set".to_owned());
            }
        }
    }
    info!(source = %source, matched = found.len(), "[K5X-DIAG] parsed kernel Kconfig");
    for &key in INTERESTING_CONFIGS {
        let val = found.get(key).map(String::as_str).unwrap_or("absent");
        info!(kconfig = key, value = val, "[K5X-DIAG] Kconfig");
    }
}

fn section_c_mounts_btf_and_cgroup(pin_root: &Path) -> Option<(Vec<u8>, aya::Btf)> {
    info!("[K5X-DIAG] --- Section C: Mounts, bpffs, Kernel BTF & Root Cgroup BPF Hooks ---");
    info!(
        self_cgroup = %read_trimmed("/proc/self/cgroup").replace('\n', " | "),
        "[K5X-DIAG] /proc/self/cgroup"
    );

    if let Ok(mounts) = std::fs::read_to_string("/proc/thread-self/mounts") {
        for line in mounts.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() >= 4
                && matches!(
                    fields[2],
                    "cgroup" | "cgroup2" | "bpf" | "debugfs" | "tracefs" | "securityfs" | "nsfs"
                )
            {
                info!(
                    fstype = fields[2],
                    mountpoint = fields[1],
                    options = fields[3],
                    "[K5X-DIAG] mount"
                );
            }
        }
    }

    // bpffs pin root inspection
    match std::fs::metadata(pin_root) {
        Ok(meta) => {
            let entries: Vec<String> = std::fs::read_dir(pin_root)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            info!(
                pin_root = %pin_root.display(),
                is_dir = meta.is_dir(),
                entry_count = entries.len(),
                entries = ?entries,
                "[K5X-DIAG] bpffs pin_root state"
            );
        }
        Err(err) => {
            warn!(
                pin_root = %pin_root.display(),
                error = %err,
                "[K5X-DIAG] bpffs pin_root stat failed"
            );
        }
    }

    // Kernel BTF inspection
    for path in ["/sys/kernel/btf/vmlinux", "/usr/lib/debug/boot/vmlinux"] {
        match std::fs::metadata(path) {
            Ok(meta) => info!(
                path,
                size = meta.len(),
                "[K5X-DIAG] kernel BTF file present"
            ),
            Err(err) => info!(path, error = %err, "[K5X-DIAG] kernel BTF file absent/unreadable"),
        }
    }
    if let Some(env_path) = std::env::var_os("HONK_VMLINUX_BTF") {
        info!(env_btf = ?env_path, "[K5X-DIAG] HONK_VMLINUX_BTF env set");
    }

    let kernel_btf = match btf::load_kernel() {
        Ok((data, parsed_aya)) => {
            info!(
                raw_bytes = data.len(),
                "[K5X-DIAG] btf::load_kernel() SUCCEEDED"
            );
            if let Some(raw_btf) = btf::Btf::parse(&data) {
                let task_mm = raw_btf.member_offset("task_struct", "mm");
                let mm_arg_start = raw_btf.member_offset("mm_struct", "arg_start");
                let sock_common = raw_btf.member_offset("sock", "__sk_common");
                let skc_cookie = raw_btf.sized_member_offset("sock_common", "skc_cookie", 8);
                let skb_priority = raw_btf.sized_member_offset("sk_buff", "priority", 4);
                let skb_mark = raw_btf.sized_member_offset("sk_buff", "mark", 4);
                let fn_udp_recvmsg = raw_btf.find_type(12, "udp_recvmsg").is_some();
                let fn_udpv6_recvmsg = raw_btf.find_type(12, "udpv6_recvmsg").is_some();
                let fn_skb_recv_udp = raw_btf.find_type(12, "__skb_recv_udp").is_some();
                info!(
                    ?task_mm,
                    ?mm_arg_start,
                    ?sock_common,
                    ?skc_cookie,
                    ?skb_priority,
                    ?skb_mark,
                    fn_udp_recvmsg,
                    fn_udpv6_recvmsg,
                    fn_skb_recv_udp,
                    "[K5X-DIAG] kernel BTF required offsets & functions"
                );
            } else {
                warn!("[K5X-DIAG] btf::Btf::parse() returned None on loaded kernel BTF");
            }
            Some((data, parsed_aya))
        }
        Err(err) => {
            warn!(error = %format_args!("{err:#}"), "[K5X-DIAG] btf::load_kernel() FAILED");
            None
        }
    };

    // Check /proc/kallsyms for kprobe targets (without leaking addresses).
    if let Ok(kallsyms) = std::fs::read_to_string("/proc/kallsyms") {
        let mut found_udp = false;
        let mut found_udp6 = false;
        let mut found_skb_udp = false;
        for line in kallsyms.lines() {
            if let Some(sym) = line.split_whitespace().nth(2) {
                match sym {
                    "udp_recvmsg" => found_udp = true,
                    "udpv6_recvmsg" => found_udp6 = true,
                    "__skb_recv_udp" => found_skb_udp = true,
                    _ => {}
                }
            }
        }
        info!(
            udp_recvmsg = found_udp,
            udpv6_recvmsg = found_udp6,
            skb_recv_udp = found_skb_udp,
            "[K5X-DIAG] /proc/kallsyms UDP trace symbol presence"
        );
    } else {
        info!("[K5X-DIAG] /proc/kallsyms unreadable");
    }

    // Root cgroup2 read-only BPF_PROG_QUERY inventory
    match detect_cgroup_path() {
        Ok(cg_path) => {
            info!(cgroup2_path = %cg_path, "[K5X-DIAG] detected cgroup2 mount");
            match std::fs::File::open(&cg_path) {
                Ok(cg_file) => {
                    let hooks: &[(&str, bpf_attach_type)] = &[
                        (
                            "CGROUP_INET_SOCK_CREATE",
                            bpf_attach_type::BPF_CGROUP_INET_SOCK_CREATE,
                        ),
                        ("CGROUP_SOCK_OPS", bpf_attach_type::BPF_CGROUP_SOCK_OPS),
                        (
                            "CGROUP_INET4_CONNECT",
                            bpf_attach_type::BPF_CGROUP_INET4_CONNECT,
                        ),
                        (
                            "CGROUP_INET6_CONNECT",
                            bpf_attach_type::BPF_CGROUP_INET6_CONNECT,
                        ),
                        (
                            "CGROUP_UDP4_SENDMSG",
                            bpf_attach_type::BPF_CGROUP_UDP4_SENDMSG,
                        ),
                        (
                            "CGROUP_UDP6_SENDMSG",
                            bpf_attach_type::BPF_CGROUP_UDP6_SENDMSG,
                        ),
                        ("CGROUP_INET4_BIND", bpf_attach_type::BPF_CGROUP_INET4_BIND),
                        ("CGROUP_INET6_BIND", bpf_attach_type::BPF_CGROUP_INET6_BIND),
                        (
                            "CGROUP_INET_SOCK_RELEASE",
                            bpf_attach_type::BPF_CGROUP_INET_SOCK_RELEASE,
                        ),
                    ];
                    for &(label, atype) in hooks {
                        let mut ids = [0u32; 32];
                        let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
                        attr.query.__bindgen_anon_1.target_fd = cg_file.as_raw_fd() as u32;
                        attr.query.attach_type = atype as u32;
                        attr.query.__bindgen_anon_2.prog_cnt = ids.len() as u32;
                        attr.query.prog_ids = ids.as_mut_ptr() as u64;
                        match raw_bpf_unit(bpf_cmd::BPF_PROG_QUERY, &mut attr) {
                            Ok(_) => {
                                let cnt = (unsafe { attr.query.__bindgen_anon_2.prog_cnt }
                                    as usize)
                                    .min(ids.len());
                                let flags = unsafe { attr.query.attach_flags };
                                let mut details = Vec::with_capacity(cnt);
                                for &id in &ids[..cnt] {
                                    details.push(describe_prog_id(id));
                                }
                                info!(
                                    hook = label,
                                    attach_type = atype as u32,
                                    prog_cnt = cnt,
                                    attach_flags = format_args!("{flags:#x}"),
                                    progs = ?details,
                                    "[K5X-DIAG] cgroup2 BPF_PROG_QUERY"
                                );
                            }
                            Err(e) => {
                                warn!(
                                    hook = label,
                                    attach_type = atype as u32,
                                    error = %fmt_errno(e),
                                    "[K5X-DIAG] cgroup2 BPF_PROG_QUERY failed"
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(cgroup2_path = %cg_path, error = %err, "[K5X-DIAG] failed to open cgroup2");
                }
            }
        }
        Err(err) => {
            warn!(error = %format_args!("{err:#}"), "[K5X-DIAG] detect_cgroup_path() failed");
        }
    }

    kernel_btf
}

fn describe_prog_id(id: u32) -> String {
    let mut gattr: bpf_attr = unsafe { core::mem::zeroed() };
    gattr.__bindgen_anon_6.__bindgen_anon_1.prog_id = id;
    let Ok(fd) = raw_bpf_fd(bpf_cmd::BPF_PROG_GET_FD_BY_ID, &mut gattr) else {
        return format!("id={id}(fd_err)");
    };
    match prog_info_from_fd(fd.as_raw_fd()) {
        Ok(info) => {
            let name_bytes: Vec<u8> = info
                .name
                .iter()
                .map(|&c| c as u8)
                .take_while(|&b| b != 0)
                .collect();
            let name = String::from_utf8_lossy(&name_bytes);
            format!(
                "id={id}(name='{}',type={},btf_id={})",
                name, info.type_, info.btf_id
            )
        }
        Err(e) => format!("id={id}(info_err={e})"),
    }
}

fn section_d_network_and_sockets() {
    info!("[K5X-DIAG] --- Section D: Socket Options, Netlink, NFQUEUE & Interface Topology ---");
    // Probe IPv4/IPv6 socket options
    match socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None) {
        Ok(sock) => {
            // SO_NETNS_COOKIE (Linux 5.14+)
            match honk_xsk::rtnl::netns_cookie(sock.as_fd()) {
                Ok(cookie) => info!(cookie, "[K5X-DIAG] SO_NETNS_COOKIE (5.14+): SUPPORTED"),
                Err(err) => warn!(
                    error = %err,
                    raw_os_error = ?err.raw_os_error(),
                    "[K5X-DIAG] SO_NETNS_COOKIE (5.14+): FAILED (expected ENOPROTOOPT on Linux < 5.14)"
                ),
            }
            // SO_COOKIE (Linux 4.12+)
            let mut cookie = 0u64;
            let mut len = size_of::<u64>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    linux_raw_sys::net::SO_COOKIE as i32,
                    (&mut cookie as *mut u64).cast(),
                    &mut len,
                )
            };
            if rc == 0 {
                info!(cookie, "[K5X-DIAG] SO_COOKIE: SUPPORTED");
            } else {
                warn!(error = %io::Error::last_os_error(), "[K5X-DIAG] SO_COOKIE: FAILED");
            }
            // SO_RCVPRIORITY (82)
            let on: libc::c_int = 1;
            let rc = unsafe {
                libc::setsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    82,
                    (&on as *const libc::c_int).cast(),
                    size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            if rc == 0 {
                info!("[K5X-DIAG] SO_RCVPRIORITY(82): SUPPORTED");
            } else {
                info!(
                    error = %io::Error::last_os_error(),
                    "[K5X-DIAG] SO_RCVPRIORITY(82): unsupported (will use eBPF receive_trace)"
                );
            }
            // SO_RCVMARK (75, Linux 5.18+)
            let rc_rm = unsafe {
                libc::setsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    linux_raw_sys::net::SO_RCVMARK as i32,
                    (&on as *const libc::c_int).cast(),
                    size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            if rc_rm == 0 {
                info!("[K5X-DIAG] SO_RCVMARK(75, 5.18+): SUPPORTED");
            } else {
                info!(
                    error = %io::Error::last_os_error(),
                    "[K5X-DIAG] SO_RCVMARK(75, 5.18+): unsupported (compat UDP/53 fallback active)"
                );
            }
            // SO_MARK
            let mark = honk_outbound::util::bypass_mark();
            match honk_outbound::util::set_mark_verified(&sock, mark) {
                Ok(()) => info!(
                    mark = format_args!("{mark:#x}"),
                    "[K5X-DIAG] SO_MARK: SUPPORTED"
                ),
                Err(err) => {
                    warn!(mark = format_args!("{mark:#x}"), error = %err, "[K5X-DIAG] SO_MARK: FAILED")
                }
            }
            // IP_TRANSPARENT
            match sock.set_ip_transparent_v4(true) {
                Ok(()) => info!("[K5X-DIAG] IP_TRANSPARENT (IPv4): SUPPORTED"),
                Err(err) => warn!(error = %err, "[K5X-DIAG] IP_TRANSPARENT (IPv4): FAILED"),
            }
        }
        Err(err) => warn!(error = %err, "[K5X-DIAG] failed to create IPv4 DGRAM probe socket"),
    }

    match socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, None) {
        Ok(sock6) => {
            let v6_transparent = sock6.set_ip_transparent_v6(true);
            info!(
                ipv6_transparent = ?v6_transparent,
                "[K5X-DIAG] AF_INET6 socket & IPV6_TRANSPARENT probe"
            );
        }
        Err(err) => warn!(error = %err, "[K5X-DIAG] AF_INET6 socket creation failed"),
    }

    // Probe NFQUEUE preflight
    match honk_nfqueue::preflight() {
        Ok(()) => info!("[K5X-DIAG] honk_nfqueue::preflight(): SUPPORTED"),
        Err(err) => info!(error = %err, "[K5X-DIAG] honk_nfqueue::preflight(): unavailable"),
    }

    // Probe network interfaces & default route
    match crate::ebpf::interface::dump_links() {
        Ok(links) => {
            info!(
                count = links.len(),
                "[K5X-DIAG] RTNL link topology snapshot"
            );
            for link in &links {
                let framing = crate::ebpf::interface::Framing::of(link.arphrd, link.flags);
                info!(
                    ifindex = link.ifindex.get(),
                    name = %link.name,
                    arphrd = link.arphrd,
                    framing = ?framing,
                    flags = format_args!("{:#x}", link.flags),
                    up = (link.flags & libc::IFF_UP as u32) != 0,
                    running = (link.flags & libc::IFF_RUNNING as u32) != 0,
                    master = ?link.master,
                    kind = ?link.kind,
                    has_mac = link.mac.is_some(),
                    "[K5X-DIAG] link"
                );
            }
        }
        Err(err) => warn!(error = %err, "[K5X-DIAG] dump_links() failed"),
    }
    info!(
        default_route_v4 = ?honk_config::config::default_route_interface(),
        default_route_all = ?honk_config::config::default_route_interfaces(),
        "[K5X-DIAG] default route interface detection"
    );
}

fn minimal_btf_with_spin_lock() -> Vec<u8> {
    // Type 1: INT u32
    // Type 2: STRUCT bpf_spin_lock { u32 val; }
    // Type 3: STRUCT locked_val { struct bpf_spin_lock lock; u32 val; }
    let mut strings = vec![0u8];
    let mut add_str = |s: &str| -> u32 {
        let off = strings.len() as u32;
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        off
    };
    let mut types = Vec::<u32>::new();
    let u32_name = add_str("u32");
    types.extend_from_slice(&[u32_name, 1 << 24, 4, 32]);
    let lock_name = add_str("bpf_spin_lock");
    types.extend_from_slice(&[lock_name, (4 << 24) | 1, 4, add_str("val"), 1, 0]);
    let val_name = add_str("locked_val");
    types.extend_from_slice(&[
        val_name,
        (4 << 24) | 2,
        8,
        add_str("lock"),
        2,
        0,
        add_str("data"),
        1,
        32,
    ]);
    assemble_btf(&types, &strings)
}

fn minimal_btf_with_u32_and_struct() -> Vec<u8> {
    // Type 1: INT u32; Type 2: INT u64; Type 3: STRUCT RoutingPolicyDescriptor (24B)
    let mut strings = vec![0u8];
    let mut add_str = |s: &str| -> u32 {
        let off = strings.len() as u32;
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        off
    };
    let mut types = Vec::<u32>::new();
    let u32_name = add_str("u32");
    types.extend_from_slice(&[u32_name, 1 << 24, 4, 32]);
    let u64_name = add_str("u64");
    types.extend_from_slice(&[u64_name, 1 << 24, 8, 64]);
    let struct_name = add_str("RoutingPolicyDescriptor");
    let members: [(&str, u32, usize); 5] = [
        ("slot", 1, offset_of!(RoutingPolicyDescriptor, slot)),
        ("features", 1, offset_of!(RoutingPolicyDescriptor, features)),
        (
            "generation",
            2,
            offset_of!(RoutingPolicyDescriptor, generation),
        ),
        (
            "domain_map_id",
            1,
            offset_of!(RoutingPolicyDescriptor, domain_map_id),
        ),
        (
            "trace_policy",
            1,
            offset_of!(RoutingPolicyDescriptor, trace_policy),
        ),
    ];
    types.extend_from_slice(&[
        struct_name,
        (4 << 24) | members.len() as u32,
        size_of::<RoutingPolicyDescriptor>() as u32,
    ]);
    for (name, type_id, byte_offset) in members {
        types.extend_from_slice(&[add_str(name), type_id, (byte_offset as u32) * 8]);
    }
    assemble_btf(&types, &strings)
}

fn assemble_btf(types: &[u32], strings: &[u8]) -> Vec<u8> {
    let type_len = (types.len() * 4) as u32;
    let str_len = strings.len() as u32;
    let mut out = Vec::with_capacity(btf::BTF_HEADER_LEN + type_len as usize + str_len as usize);
    out.extend_from_slice(&[0x9f, 0xeb, 1, 0]);
    for word in [btf::BTF_HEADER_LEN as u32, 0, type_len, type_len, str_len] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    for &word in types {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(strings);
    out
}

fn load_raw_btf_logged(bytes: &[u8]) -> Result<OwnedFd, (i32, String)> {
    let mut log = vec![0u8; PROBE_LOG_BUF_SIZE];
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_7.btf = bytes.as_ptr() as u64;
    attr.__bindgen_anon_7.btf_size = bytes.len() as u32;
    attr.__bindgen_anon_7.btf_log_buf = log.as_mut_ptr() as u64;
    attr.__bindgen_anon_7.btf_log_size = log.len() as u32;
    attr.__bindgen_anon_7.btf_log_level = 1;
    match raw_bpf_fd(bpf_cmd::BPF_BTF_LOAD, &mut attr) {
        Ok(fd) => Ok(fd),
        Err(e) => Err((e, cstr_from_buf(&log))),
    }
}

fn probe_map_create(
    label: &str,
    map_type: bpf_map_type,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    map_flags: u32,
    btf_fd: Option<RawFd>,
    btf_key_id: u32,
    btf_value_id: u32,
    inner_map_fd: Option<RawFd>,
) -> Option<OwnedFd> {
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_1.map_type = map_type as u32;
    attr.__bindgen_anon_1.key_size = key_size;
    attr.__bindgen_anon_1.value_size = value_size;
    attr.__bindgen_anon_1.max_entries = max_entries;
    attr.__bindgen_anon_1.map_flags = map_flags;
    if let Some(fd) = btf_fd {
        attr.__bindgen_anon_1.btf_fd = fd as u32;
        attr.__bindgen_anon_1.btf_key_type_id = btf_key_id;
        attr.__bindgen_anon_1.btf_value_type_id = btf_value_id;
    }
    if let Some(fd) = inner_map_fd {
        attr.__bindgen_anon_1.inner_map_fd = fd as u32;
    }
    match raw_bpf_fd(bpf_cmd::BPF_MAP_CREATE, &mut attr) {
        Ok(fd) => {
            info!(
                probe = label,
                map_type = map_type as u32,
                key_size,
                value_size,
                max_entries,
                flags = format_args!("{map_flags:#x}"),
                "[K5X-DIAG] map probe: OK"
            );
            Some(fd)
        }
        Err(e) => {
            warn!(
                probe = label,
                map_type = map_type as u32,
                key_size,
                value_size,
                max_entries,
                flags = format_args!("{map_flags:#x}"),
                error = %fmt_errno(e),
                "[K5X-DIAG] map probe: FAILED"
            );
            None
        }
    }
}

fn probe_minimal_prog(
    label: &str,
    prog_type: bpf_prog_type,
    expected_attach_type: Option<bpf_attach_type>,
    ret_val: i32,
) -> Option<OwnedFd> {
    let insns = [mov64_imm(0, ret_val), exit_insn()];
    let license = b"GPL\0";
    let mut log = vec![0u8; PROBE_LOG_BUF_SIZE];
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_3.prog_type = prog_type as u32;
    if let Some(eat) = expected_attach_type {
        attr.__bindgen_anon_3.expected_attach_type = eat as u32;
    }
    attr.__bindgen_anon_3.insn_cnt = insns.len() as u32;
    attr.__bindgen_anon_3.insns = insns.as_ptr() as u64;
    attr.__bindgen_anon_3.license = license.as_ptr() as u64;
    attr.__bindgen_anon_3.log_level = 1;
    attr.__bindgen_anon_3.log_size = log.len() as u32;
    attr.__bindgen_anon_3.log_buf = log.as_mut_ptr() as u64;
    match raw_bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr) {
        Ok(fd) => {
            info!(probe = label, "[K5X-DIAG] prog_type probe: OK");
            Some(fd)
        }
        Err(e) => {
            let log_text = cstr_from_buf(&log);
            warn!(
                probe = label,
                error = %fmt_errno(e),
                verifier = %log_text.lines().take(6).collect::<Vec<_>>().join(" | "),
                "[K5X-DIAG] prog_type probe: FAILED"
            );
            None
        }
    }
}

fn probe_helper_for_prog(
    prog_label: &str,
    prog_type: bpf_prog_type,
    expected_attach_type: Option<bpf_attach_type>,
    helper_label: &str,
    helper_id: bpf_func_id,
) {
    let insns = [call_helper(helper_id), exit_insn()];
    let license = b"GPL\0";
    let mut log = vec![0u8; 4096];
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_3.prog_type = prog_type as u32;
    if let Some(eat) = expected_attach_type {
        attr.__bindgen_anon_3.expected_attach_type = eat as u32;
    }
    attr.__bindgen_anon_3.insn_cnt = insns.len() as u32;
    attr.__bindgen_anon_3.insns = insns.as_ptr() as u64;
    attr.__bindgen_anon_3.license = license.as_ptr() as u64;
    attr.__bindgen_anon_3.log_level = 1;
    attr.__bindgen_anon_3.log_size = log.len() as u32;
    attr.__bindgen_anon_3.log_buf = log.as_mut_ptr() as u64;
    match raw_bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr) {
        Ok(_fd) => {
            info!(
                prog_type = prog_label,
                helper = helper_label,
                func_id = helper_id as u32,
                supported = true,
                detail = "loaded",
                "[K5X-DIAG] helper probe"
            );
        }
        Err(e) => {
            let text = cstr_from_buf(&log);
            let reason_line = text
                .lines()
                .find(|l| {
                    l.contains("invalid func")
                        || l.contains("unknown func")
                        || l.contains("cannot use helper")
                        || l.contains("R1 ")
                        || l.contains("expected=")
                })
                .or_else(|| text.lines().rev().find(|l| !l.trim().is_empty()))
                .unwrap_or("<no verifier log>");
            let unsupported = text.is_empty()
                || text.contains("invalid func ")
                || text.contains("unknown func ")
                || text.contains("program of this type cannot use helper ");
            if unsupported {
                warn!(
                    prog_type = prog_label,
                    helper = helper_label,
                    func_id = helper_id as u32,
                    supported = false,
                    error = %fmt_errno(e),
                    verifier_reason = %reason_line,
                    "[K5X-DIAG] helper probe: UNSUPPORTED"
                );
            } else {
                info!(
                    prog_type = prog_label,
                    helper = helper_label,
                    func_id = helper_id as u32,
                    supported = true,
                    verifier_reason = %reason_line,
                    "[K5X-DIAG] helper probe"
                );
            }
        }
    }
}

fn synthetic_freplace_btf() -> Vec<u8> {
    let mut strings = vec![0u8];
    let mut add_str = |s: &str| -> u32 {
        let off = strings.len() as u32;
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        off
    };
    let int_name = add_str("int");
    let ctx_name = add_str("ctx");
    let main_name = add_str("k5x_tc_main");
    let slot_name = add_str("k5x_slot_fn");
    // Type 1: INT int (4B, 32b)
    // Type 2: PTR -> void (type 0)
    // Type 3: FUNC_PROTO (ctx: ptr) -> int
    // Type 4: FUNC k5x_tc_main (STATIC = 0) -> proto 3
    // Type 5: FUNC_PROTO () -> int
    // Type 6: FUNC k5x_slot_fn (GLOBAL = 1) -> proto 5
    let types = [
        int_name,
        1 << 24,
        4,
        32,
        0,
        2 << 24,
        0,
        0,
        (13 << 24) | 1,
        1,
        ctx_name,
        2,
        main_name,
        12 << 24,
        3,
        0,
        13 << 24,
        1,
        slot_name,
        (12 << 24) | 1,
        5,
    ];
    assemble_btf(&types, &strings)
}

fn probe_synthetic_freplace() {
    let btf_bytes = synthetic_freplace_btf();
    let btf_fd = match load_raw_btf_logged(&btf_bytes) {
        Ok(fd) => {
            info!("[K5X-DIAG] BTF_FUNC_GLOBAL (5.6+): OK");
            fd
        }
        Err((e, log)) => {
            warn!(
                error = %fmt_errno(e),
                log = %log,
                "[K5X-DIAG] BTF_FUNC_GLOBAL (5.6+): FAILED (cannot run synthetic freplace probe)"
            );
            return;
        }
    };
    // 4-insn SCHED_CLS target calling global subprog at insn 2:
    //   0: call +1 (BPF_PSEUDO_CALL -> insn 2)
    //   1: exit
    //   2: mov64 r0, 0
    //   3: exit
    let target_insns = [
        insn((BPF_JMP | BPF_CALL) as u8, 0, 1, 0, 1),
        exit_insn(),
        mov64_imm(0, 0),
        exit_insn(),
    ];
    let target_funcs = [
        bpf_func_info {
            insn_off: 0,
            type_id: 4,
        },
        bpf_func_info {
            insn_off: 2,
            type_id: 6,
        },
    ];
    let license = b"GPL\0";
    let mut log = vec![0u8; PROBE_LOG_BUF_SIZE];
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_3.prog_type = bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS as u32;
    attr.__bindgen_anon_3.insn_cnt = target_insns.len() as u32;
    attr.__bindgen_anon_3.insns = target_insns.as_ptr() as u64;
    attr.__bindgen_anon_3.license = license.as_ptr() as u64;
    attr.__bindgen_anon_3.prog_name = b"k5x_tc_target\0\0\0".map(|b| b as libc::c_char);
    attr.__bindgen_anon_3.prog_btf_fd = btf_fd.as_raw_fd() as u32;
    attr.__bindgen_anon_3.func_info_rec_size = size_of::<bpf_func_info>() as u32;
    attr.__bindgen_anon_3.func_info = target_funcs.as_ptr() as u64;
    attr.__bindgen_anon_3.func_info_cnt = target_funcs.len() as u32;
    attr.__bindgen_anon_3.log_level = 1;
    attr.__bindgen_anon_3.log_size = log.len() as u32;
    attr.__bindgen_anon_3.log_buf = log.as_mut_ptr() as u64;

    let target_fd = match raw_bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr) {
        Ok(fd) => {
            let pinfo = prog_info_from_fd(fd.as_raw_fd()).ok();
            info!(
                prog_id = pinfo.map(|i| i.id),
                jited_len = pinfo.map(|i| i.jited_prog_len),
                "[K5X-DIAG] synthetic SCHED_CLS with BTF_FUNC_GLOBAL subprog: OK"
            );
            fd
        }
        Err(e) => {
            warn!(
                error = %fmt_errno(e),
                verifier = %cstr_from_buf(&log),
                "[K5X-DIAG] synthetic SCHED_CLS with BTF_FUNC_GLOBAL subprog: FAILED"
            );
            return;
        }
    };

    // Load a minimal BPF_PROG_TYPE_EXT targeting `k5x_slot_fn` (type_id 6)
    let ext_insns = [mov64_imm(0, 1), exit_insn()];
    let ext_funcs = [bpf_func_info {
        insn_off: 0,
        type_id: 6,
    }];
    log.fill(0);
    let mut eattr: bpf_attr = unsafe { core::mem::zeroed() };
    eattr.__bindgen_anon_3.prog_type = bpf_prog_type::BPF_PROG_TYPE_EXT as u32;
    eattr.__bindgen_anon_3.insn_cnt = ext_insns.len() as u32;
    eattr.__bindgen_anon_3.insns = ext_insns.as_ptr() as u64;
    eattr.__bindgen_anon_3.license = license.as_ptr() as u64;
    eattr.__bindgen_anon_3.prog_name = b"k5x_ext_synth\0\0\0".map(|b| b as libc::c_char);
    eattr.__bindgen_anon_3.prog_btf_fd = btf_fd.as_raw_fd() as u32;
    eattr.__bindgen_anon_3.func_info_rec_size = size_of::<bpf_func_info>() as u32;
    eattr.__bindgen_anon_3.func_info = ext_funcs.as_ptr() as u64;
    eattr.__bindgen_anon_3.func_info_cnt = ext_funcs.len() as u32;
    eattr.__bindgen_anon_3.attach_btf_id = 6;
    eattr.__bindgen_anon_3.__bindgen_anon_1.attach_prog_fd = target_fd.as_raw_fd() as u32;
    eattr.__bindgen_anon_3.log_level = 1;
    eattr.__bindgen_anon_3.log_size = log.len() as u32;
    eattr.__bindgen_anon_3.log_buf = log.as_mut_ptr() as u64;

    let ext_fd = match raw_bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut eattr) {
        Ok(fd) => {
            let pinfo = prog_info_from_fd(fd.as_raw_fd()).ok();
            info!(
                prog_id = pinfo.map(|i| i.id),
                jited_len = pinfo.map(|i| i.jited_prog_len),
                "[K5X-DIAG] synthetic BPF_PROG_TYPE_EXT (freplace, 5.6+) LOAD: OK"
            );
            fd
        }
        Err(e) => {
            warn!(
                error = %fmt_errno(e),
                verifier = %cstr_from_buf(&log),
                "[K5X-DIAG] synthetic BPF_PROG_TYPE_EXT (freplace, 5.6+) LOAD: FAILED"
            );
            return;
        }
    };

    let mut lattr: bpf_attr = unsafe { core::mem::zeroed() };
    lattr.link_create.__bindgen_anon_1.prog_fd = ext_fd.as_raw_fd() as u32;
    lattr.link_create.__bindgen_anon_2.target_fd = target_fd.as_raw_fd() as u32;
    lattr.link_create.__bindgen_anon_3.target_btf_id = 6;
    lattr.link_create.attach_type = 0;
    match raw_bpf_fd(bpf_cmd::BPF_LINK_CREATE, &mut lattr) {
        Ok(_link) => info!("[K5X-DIAG] synthetic BPF_LINK_CREATE(EXT freplace, 5.7+): OK"),
        Err(e) => warn!(
            error = %fmt_errno(e),
            "[K5X-DIAG] synthetic BPF_LINK_CREATE(EXT freplace, 5.7+): FAILED"
        ),
    }
}

fn section_e_bpf_syscall_matrix() {
    info!(
        "[K5X-DIAG] --- Section E: Direct SYS_bpf Capability Matrix (Maps, BTF, Progs, Links, Helpers) ---"
    );

    // 1. Minimal BTF probes
    let spin_btf_fd = match load_raw_btf_logged(&minimal_btf_with_spin_lock()) {
        Ok(fd) => {
            info!("[K5X-DIAG] BPF_BTF_LOAD (minimal spin_lock struct): OK");
            Some(fd)
        }
        Err((e, log)) => {
            warn!(error = %fmt_errno(e), log = %log, "[K5X-DIAG] BPF_BTF_LOAD (minimal spin_lock struct): FAILED");
            None
        }
    };
    let desc_btf_fd = match load_raw_btf_logged(&minimal_btf_with_u32_and_struct()) {
        Ok(fd) => {
            info!("[K5X-DIAG] BPF_BTF_LOAD (RoutingPolicyDescriptor struct): OK");
            Some(fd)
        }
        Err((e, log)) => {
            warn!(error = %fmt_errno(e), log = %log, "[K5X-DIAG] BPF_BTF_LOAD (RoutingPolicyDescriptor struct): FAILED");
            None
        }
    };

    // Probe BTF_FUNC_GLOBAL (Linux 5.6+) AND synthetic BPF_PROG_TYPE_EXT (freplace) + BPF_LINK_CREATE(EXT)
    probe_synthetic_freplace();

    // 2. Map types & flags
    let _ = probe_map_create(
        "ARRAY",
        bpf_map_type::BPF_MAP_TYPE_ARRAY,
        4,
        8,
        1,
        0,
        None,
        0,
        0,
        None,
    );
    let _ = probe_map_create(
        "ARRAY_MMAPABLE(5.5+)",
        bpf_map_type::BPF_MAP_TYPE_ARRAY,
        4,
        8,
        1,
        BPF_F_MMAPABLE,
        None,
        0,
        0,
        None,
    );
    let _ = probe_map_create(
        "PERCPU_ARRAY",
        bpf_map_type::BPF_MAP_TYPE_PERCPU_ARRAY,
        4,
        8,
        1,
        0,
        None,
        0,
        0,
        None,
    );
    let hash_fd = probe_map_create(
        "HASH_NO_PREALLOC",
        bpf_map_type::BPF_MAP_TYPE_HASH,
        4,
        8,
        16,
        BPF_F_NO_PREALLOC,
        None,
        0,
        0,
        None,
    );
    let _ = probe_map_create(
        "LRU_HASH",
        bpf_map_type::BPF_MAP_TYPE_LRU_HASH,
        4,
        8,
        16,
        0,
        None,
        0,
        0,
        None,
    );
    let _ = probe_map_create(
        "LRU_PERCPU_HASH",
        bpf_map_type::BPF_MAP_TYPE_LRU_PERCPU_HASH,
        4,
        8,
        16,
        0,
        None,
        0,
        0,
        None,
    );
    let _ = probe_map_create(
        "LPM_TRIE",
        bpf_map_type::BPF_MAP_TYPE_LPM_TRIE,
        8,
        8,
        16,
        BPF_F_NO_PREALLOC,
        None,
        0,
        0,
        None,
    );
    let _ = probe_map_create(
        "SOCKMAP",
        bpf_map_type::BPF_MAP_TYPE_SOCKMAP,
        4,
        4,
        4,
        0,
        None,
        0,
        0,
        None,
    );
    let _ = probe_map_create(
        "RINGBUF(5.8+)",
        bpf_map_type::BPF_MAP_TYPE_RINGBUF,
        0,
        0,
        4096,
        0,
        None,
        0,
        0,
        None,
    );
    if let Some(btf_fd) = desc_btf_fd.as_ref() {
        let _ = probe_map_create(
            "SK_STORAGE(5.2+,BTF)",
            bpf_map_type::BPF_MAP_TYPE_SK_STORAGE,
            4,
            24,
            0,
            BPF_F_NO_PREALLOC,
            Some(btf_fd.as_raw_fd()),
            1,
            3,
            None,
        );
    }

    // 3. Spin-lock maps + BPF_F_LOCK + BPF_MAP_LOOKUP_BATCH
    if let Some(btf_fd) = spin_btf_fd.as_ref() {
        if let Some(locked_hash) = probe_map_create(
            "HASH_SPIN_LOCK(5.1+,NO_PREALLOC)",
            bpf_map_type::BPF_MAP_TYPE_HASH,
            4,
            8,
            16,
            BPF_F_NO_PREALLOC,
            Some(btf_fd.as_raw_fd()),
            1,
            3,
            None,
        ) {
            let key = 1u32;
            let val = [0u32, 42u32];
            let mut uattr: bpf_attr = unsafe { core::mem::zeroed() };
            uattr.__bindgen_anon_2.map_fd = locked_hash.as_raw_fd() as u32;
            uattr.__bindgen_anon_2.key = (&key as *const u32) as u64;
            uattr.__bindgen_anon_2.__bindgen_anon_1.value = val.as_ptr() as u64;
            uattr.__bindgen_anon_2.flags = BPF_F_LOCK as u64;
            let upd = raw_bpf_unit(bpf_cmd::BPF_MAP_UPDATE_ELEM, &mut uattr);
            let mut out = [0u32; 2];
            let mut lattr: bpf_attr = unsafe { core::mem::zeroed() };
            lattr.__bindgen_anon_2.map_fd = locked_hash.as_raw_fd() as u32;
            lattr.__bindgen_anon_2.key = (&key as *const u32) as u64;
            lattr.__bindgen_anon_2.__bindgen_anon_1.value = out.as_mut_ptr() as u64;
            lattr.__bindgen_anon_2.flags = BPF_F_LOCK as u64;
            let lkp = raw_bpf_unit(bpf_cmd::BPF_MAP_LOOKUP_ELEM, &mut lattr);
            info!(
                update_locked = ?upd.map_err(fmt_errno),
                lookup_locked = ?lkp.map_err(fmt_errno),
                value_read = out[1],
                "[K5X-DIAG] HASH BPF_F_LOCK update/lookup probe"
            );
            // Probe BPF_MAP_LOOKUP_BATCH with BPF_F_LOCK
            let mut bkeys = [0u32; 4];
            let mut bvals = [[0u32; 2]; 4];
            let mut out_batch = 0u32;
            let mut battr: bpf_attr = unsafe { core::mem::zeroed() };
            battr.batch.map_fd = locked_hash.as_raw_fd() as u32;
            battr.batch.out_batch = (&mut out_batch as *mut u32) as u64;
            battr.batch.keys = bkeys.as_mut_ptr() as u64;
            battr.batch.values = bvals.as_mut_ptr() as u64;
            battr.batch.count = 4;
            battr.batch.elem_flags = BPF_F_LOCK as u64;
            let batch_res = raw_bpf_unit(bpf_cmd::BPF_MAP_LOOKUP_BATCH, &mut battr);
            info!(
                result = ?batch_res.map_err(fmt_errno),
                count = unsafe { battr.batch.count },
                "[K5X-DIAG] BPF_MAP_LOOKUP_BATCH (with BPF_F_LOCK) probe"
            );
        }
    }
    if let Some(hfd) = hash_fd.as_ref() {
        let key = 1u32;
        let val = 99u64;
        let mut uattr: bpf_attr = unsafe { core::mem::zeroed() };
        uattr.__bindgen_anon_2.map_fd = hfd.as_raw_fd() as u32;
        uattr.__bindgen_anon_2.key = (&key as *const u32) as u64;
        uattr.__bindgen_anon_2.__bindgen_anon_1.value = (&val as *const u64) as u64;
        let _ = raw_bpf_unit(bpf_cmd::BPF_MAP_UPDATE_ELEM, &mut uattr);
        let mut bkeys = [0u32; 4];
        let mut bvals = [0u64; 4];
        let mut out_batch = 0u32;
        let mut battr: bpf_attr = unsafe { core::mem::zeroed() };
        battr.batch.map_fd = hfd.as_raw_fd() as u32;
        battr.batch.out_batch = (&mut out_batch as *mut u32) as u64;
        battr.batch.keys = bkeys.as_mut_ptr() as u64;
        battr.batch.values = bvals.as_mut_ptr() as u64;
        battr.batch.count = 4;
        let batch_res = raw_bpf_unit(bpf_cmd::BPF_MAP_LOOKUP_BATCH, &mut battr);
        info!(
            result = ?batch_res.map_err(fmt_errno),
            count = unsafe { battr.batch.count },
            "[K5X-DIAG] BPF_MAP_LOOKUP_BATCH (plain hash, 5.6+) probe"
        );
    }

    // 4. ARRAY_OF_MAPS compatibility matrix (critical for 5.x/6.1 bpf_map_meta_equal)
    if let Some(btf_fd) = desc_btf_fd.as_ref() {
        let untyped_desc = probe_map_create(
            "inner_desc_untyped",
            bpf_map_type::BPF_MAP_TYPE_ARRAY,
            4,
            size_of::<RoutingPolicyDescriptor>() as u32,
            1,
            0,
            None,
            0,
            0,
            None,
        );
        let typed_desc = probe_map_create(
            "inner_desc_btf_struct",
            bpf_map_type::BPF_MAP_TYPE_ARRAY,
            4,
            size_of::<RoutingPolicyDescriptor>() as u32,
            1,
            0,
            Some(btf_fd.as_raw_fd()),
            1,
            3,
            None,
        );
        if let Some(ref template) = typed_desc
            && let Some(outer) = probe_map_create(
                "ARRAY_OF_MAPS(btf_struct_template)",
                bpf_map_type::BPF_MAP_TYPE_ARRAY_OF_MAPS,
                4,
                4,
                1,
                0,
                None,
                0,
                0,
                Some(template.as_raw_fd()),
            )
        {
            for (kind, inner) in [
                ("untyped_inner", untyped_desc.as_ref()),
                ("btf_struct_inner", typed_desc.as_ref()),
            ] {
                if let Some(inner_fd) = inner {
                    let key = 0u32;
                    let val = inner_fd.as_raw_fd() as u32;
                    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
                    attr.__bindgen_anon_2.map_fd = outer.as_raw_fd() as u32;
                    attr.__bindgen_anon_2.key = (&key as *const u32) as u64;
                    attr.__bindgen_anon_2.__bindgen_anon_1.value = (&val as *const u32) as u64;
                    let res = raw_bpf_unit(bpf_cmd::BPF_MAP_UPDATE_ELEM, &mut attr);
                    info!(
                        template = "btf_struct",
                        inserted = kind,
                        result = ?res.map_err(fmt_errno),
                        "[K5X-DIAG] ARRAY_OF_MAPS update compatibility (ROUTING_POLICY_ROOT shape)"
                    );
                }
            }
        }
        // RETIRE_GRACE_ROOT shape: BTF-typed u32 array template vs untyped u32 array inner
        let typed_u32 = probe_map_create(
            "inner_u32_btf",
            bpf_map_type::BPF_MAP_TYPE_ARRAY,
            4,
            4,
            1,
            0,
            Some(btf_fd.as_raw_fd()),
            1,
            1,
            None,
        );
        let untyped_u32 = probe_map_create(
            "inner_u32_untyped",
            bpf_map_type::BPF_MAP_TYPE_ARRAY,
            4,
            4,
            1,
            0,
            None,
            0,
            0,
            None,
        );
        if let Some(ref template) = typed_u32
            && let Some(outer) = probe_map_create(
                "ARRAY_OF_MAPS(btf_u32_template)",
                bpf_map_type::BPF_MAP_TYPE_ARRAY_OF_MAPS,
                4,
                4,
                1,
                0,
                None,
                0,
                0,
                Some(template.as_raw_fd()),
            )
            && let Some(inner_fd) = untyped_u32.as_ref()
        {
            let key = 0u32;
            let val = inner_fd.as_raw_fd() as u32;
            let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
            attr.__bindgen_anon_2.map_fd = outer.as_raw_fd() as u32;
            attr.__bindgen_anon_2.key = (&key as *const u32) as u64;
            attr.__bindgen_anon_2.__bindgen_anon_1.value = (&val as *const u32) as u64;
            let res = raw_bpf_unit(bpf_cmd::BPF_MAP_UPDATE_ELEM, &mut attr);
            info!(
                template = "btf_u32",
                inserted = "untyped_u32",
                result = ?res.map_err(fmt_errno),
                "[K5X-DIAG] ARRAY_OF_MAPS update compatibility (RETIRE_GRACE_ROOT shape)"
            );
        }
    }

    // 5. Program types & isolated BPF_LINK_CREATE probes
    let sched_fd = probe_minimal_prog("SCHED_CLS", bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS, None, 0);
    let _ = probe_minimal_prog(
        "CGROUP_SOCK(SOCK_CREATE)",
        bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK,
        Some(bpf_attach_type::BPF_CGROUP_INET_SOCK_CREATE),
        1,
    );
    let _ = probe_minimal_prog(
        "CGROUP_SOCK_ADDR(INET4_CONNECT)",
        bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
        Some(bpf_attach_type::BPF_CGROUP_INET4_CONNECT),
        1,
    );
    let _ = probe_minimal_prog(
        "SOCK_OPS",
        bpf_prog_type::BPF_PROG_TYPE_SOCK_OPS,
        Some(bpf_attach_type::BPF_CGROUP_SOCK_OPS),
        1,
    );
    let sk_lookup_fd = probe_minimal_prog(
        "SK_LOOKUP(5.9+)",
        bpf_prog_type::BPF_PROG_TYPE_SK_LOOKUP,
        Some(bpf_attach_type::BPF_SK_LOOKUP),
        1,
    );
    let _ = probe_minimal_prog("KPROBE", bpf_prog_type::BPF_PROG_TYPE_KPROBE, None, 0);

    // Test BPF_LINK_CREATE for SK_LOOKUP and TCX inside a disposable unshared netns!
    let sk_lookup_raw = sk_lookup_fd.as_ref().map(|f| f.as_raw_fd());
    let sched_raw = sched_fd.as_ref().map(|f| f.as_raw_fd());
    let _ = std::thread::spawn(move || {
        if let Err(err) = nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNET) {
            warn!(error = %err, "[K5X-DIAG] disposable netns unshare(CLONE_NEWNET) failed");
            return;
        }
        info!("[K5X-DIAG] disposable netns unshare(CLONE_NEWNET): OK");
        if let Ok(ns_file) = std::fs::File::open("/proc/thread-self/ns/net") {
            if let Some(prog_fd) = sk_lookup_raw {
                let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
                attr.link_create.__bindgen_anon_1.prog_fd = prog_fd as u32;
                attr.link_create.__bindgen_anon_2.target_fd = ns_file.as_raw_fd() as u32;
                attr.link_create.attach_type = bpf_attach_type::BPF_SK_LOOKUP as u32;
                match raw_bpf_fd(bpf_cmd::BPF_LINK_CREATE, &mut attr) {
                    Ok(_link) => info!("[K5X-DIAG] BPF_LINK_CREATE(BPF_SK_LOOKUP, 5.9+): OK"),
                    Err(e) => warn!(error = %fmt_errno(e), "[K5X-DIAG] BPF_LINK_CREATE(BPF_SK_LOOKUP, 5.9+): FAILED"),
                }
            }
        }
        if let Some(prog_fd) = sched_raw {
            // Test TCX link_create on lo (ifindex 1) in the disposable netns
            let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
            attr.link_create.__bindgen_anon_1.prog_fd = prog_fd as u32;
            attr.link_create.__bindgen_anon_2.target_ifindex = 1;
            attr.link_create.attach_type = bpf_attach_type::BPF_TCX_INGRESS as u32;
            match raw_bpf_fd(bpf_cmd::BPF_LINK_CREATE, &mut attr) {
                Ok(_link) => info!("[K5X-DIAG] BPF_LINK_CREATE(BPF_TCX_INGRESS, 6.6+): OK"),
                Err(e) => info!(error = %fmt_errno(e), "[K5X-DIAG] BPF_LINK_CREATE(BPF_TCX_INGRESS, 6.6+): unavailable (will fall back to Netlink clsact)"),
            }
            // Test Netlink clsact + cls_bpf attach on lo (ifindex 1) in the disposable netns
            match crate::netlink::NlSock::new().and_then(|mut nl| {
                let (prio, handle) = nl.tc_attach_bpf(1, false, prog_fd, "k5x_probe", 0, 0, true)?;
                let verified = nl.tc_has_bpf_filter(1, false, prio, handle)?;
                let _ = nl.tc_detach_bpf(1, false, prio, handle);
                Ok((prio, handle, verified))
            }) {
                Ok((prio, handle, verified)) => info!(
                    prio,
                    handle,
                    verified,
                    "[K5X-DIAG] Netlink clsact + cls_bpf attach/verify/detach on disposable lo: OK"
                ),
                Err(err) => warn!(
                    error = %err,
                    raw_os_error = ?err.raw_os_error(),
                    "[K5X-DIAG] Netlink clsact + cls_bpf attach on disposable lo: FAILED"
                ),
            }
        }
    })
    .join();

    // 6. Critical BPF Helper-per-Program-Type matrix
    let helper_matrix: &[(
        &str,
        bpf_prog_type,
        Option<bpf_attach_type>,
        &str,
        bpf_func_id,
    )] = &[
        // SCHED_CLS (TC)
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_sk_storage_get(5.11+)",
            bpf_func_id::BPF_FUNC_sk_storage_get,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_sk_assign(5.6+)",
            bpf_func_id::BPF_FUNC_sk_assign,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_skc_lookup_tcp(5.2+)",
            bpf_func_id::BPF_FUNC_skc_lookup_tcp,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_sk_lookup_udp(4.20+)",
            bpf_func_id::BPF_FUNC_sk_lookup_udp,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_sk_fullsock(5.1+)",
            bpf_func_id::BPF_FUNC_sk_fullsock,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_redirect_peer(5.10+)",
            bpf_func_id::BPF_FUNC_redirect_peer,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_redirect_neigh(5.10+)",
            bpf_func_id::BPF_FUNC_redirect_neigh,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_ringbuf_reserve(5.8+)",
            bpf_func_id::BPF_FUNC_ringbuf_reserve,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_spin_lock(5.1+)",
            bpf_func_id::BPF_FUNC_spin_lock,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_fib_lookup(4.18+)",
            bpf_func_id::BPF_FUNC_fib_lookup,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_skb_change_head",
            bpf_func_id::BPF_FUNC_skb_change_head,
        ),
        (
            "SCHED_CLS",
            bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS,
            None,
            "bpf_skb_load_bytes_relative",
            bpf_func_id::BPF_FUNC_skb_load_bytes_relative,
        ),
        // CGROUP_SOCK (sock_create)
        (
            "CGROUP_SOCK",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK,
            Some(bpf_attach_type::BPF_CGROUP_INET_SOCK_CREATE),
            "bpf_sk_storage_get(5.2+)",
            bpf_func_id::BPF_FUNC_sk_storage_get,
        ),
        (
            "CGROUP_SOCK",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK,
            Some(bpf_attach_type::BPF_CGROUP_INET_SOCK_CREATE),
            "bpf_get_current_comm",
            bpf_func_id::BPF_FUNC_get_current_comm,
        ),
        (
            "CGROUP_SOCK",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK,
            Some(bpf_attach_type::BPF_CGROUP_INET_SOCK_CREATE),
            "bpf_get_current_task",
            bpf_func_id::BPF_FUNC_get_current_task,
        ),
        (
            "CGROUP_SOCK",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK,
            Some(bpf_attach_type::BPF_CGROUP_INET_SOCK_CREATE),
            "bpf_probe_read_kernel(5.5+)",
            bpf_func_id::BPF_FUNC_probe_read_kernel,
        ),
        (
            "CGROUP_SOCK",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK,
            Some(bpf_attach_type::BPF_CGROUP_INET_SOCK_CREATE),
            "bpf_probe_read_user_str(5.5+)",
            bpf_func_id::BPF_FUNC_probe_read_user_str,
        ),
        (
            "CGROUP_SOCK",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK,
            Some(bpf_attach_type::BPF_CGROUP_INET_SOCK_CREATE),
            "bpf_loop(5.17+)",
            bpf_func_id::BPF_FUNC_loop,
        ),
        // CGROUP_SOCK_ADDR (connect4)
        (
            "CGROUP_SOCK_ADDR",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
            Some(bpf_attach_type::BPF_CGROUP_INET4_CONNECT),
            "bpf_sk_storage_get(5.2+)",
            bpf_func_id::BPF_FUNC_sk_storage_get,
        ),
        (
            "CGROUP_SOCK_ADDR",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
            Some(bpf_attach_type::BPF_CGROUP_INET4_CONNECT),
            "bpf_get_current_pid_tgid(5.7+)",
            bpf_func_id::BPF_FUNC_get_current_pid_tgid,
        ),
        (
            "CGROUP_SOCK_ADDR",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
            Some(bpf_attach_type::BPF_CGROUP_INET4_CONNECT),
            "bpf_get_current_comm(5.7+)",
            bpf_func_id::BPF_FUNC_get_current_comm,
        ),
        (
            "CGROUP_SOCK_ADDR",
            bpf_prog_type::BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
            Some(bpf_attach_type::BPF_CGROUP_INET4_CONNECT),
            "bpf_loop(5.17+)",
            bpf_func_id::BPF_FUNC_loop,
        ),
        // SOCK_OPS
        (
            "SOCK_OPS",
            bpf_prog_type::BPF_PROG_TYPE_SOCK_OPS,
            Some(bpf_attach_type::BPF_CGROUP_SOCK_OPS),
            "bpf_get_netns_cookie(5.15+)",
            bpf_func_id::BPF_FUNC_get_netns_cookie,
        ),
        (
            "SOCK_OPS",
            bpf_prog_type::BPF_PROG_TYPE_SOCK_OPS,
            Some(bpf_attach_type::BPF_CGROUP_SOCK_OPS),
            "bpf_sk_storage_get(5.2+)",
            bpf_func_id::BPF_FUNC_sk_storage_get,
        ),
        (
            "SOCK_OPS",
            bpf_prog_type::BPF_PROG_TYPE_SOCK_OPS,
            Some(bpf_attach_type::BPF_CGROUP_SOCK_OPS),
            "bpf_spin_lock(5.1+)",
            bpf_func_id::BPF_FUNC_spin_lock,
        ),
        // SK_LOOKUP
        (
            "SK_LOOKUP",
            bpf_prog_type::BPF_PROG_TYPE_SK_LOOKUP,
            Some(bpf_attach_type::BPF_SK_LOOKUP),
            "bpf_sk_assign(5.9+)",
            bpf_func_id::BPF_FUNC_sk_assign,
        ),
        // KPROBE
        (
            "KPROBE",
            bpf_prog_type::BPF_PROG_TYPE_KPROBE,
            None,
            "bpf_probe_read_kernel(5.5+)",
            bpf_func_id::BPF_FUNC_probe_read_kernel,
        ),
    ];
    for &(prog_label, prog_type, eat, helper_label, helper_id) in helper_matrix {
        probe_helper_for_prog(prog_label, prog_type, eat, helper_label, helper_id);
    }
}

fn btf_kind_histogram(btf_bytes: &[u8]) -> BTreeMap<u32, usize> {
    let mut hist = BTreeMap::new();
    let Some(parsed) = btf::Btf::parse(btf_bytes) else {
        return hist;
    };
    let header_len = u32::from_le_bytes(btf_bytes[4..8].try_into().unwrap()) as usize;
    let type_off = u32::from_le_bytes(btf_bytes[8..12].try_into().unwrap()) as usize;
    let type_len = u32::from_le_bytes(btf_bytes[12..16].try_into().unwrap()) as usize;
    let mut cursor = header_len + type_off;
    let end = cursor + type_len;
    while cursor + 12 <= end {
        let Some(info) = parsed.u32_at(cursor + 4) else {
            break;
        };
        let kind = (info >> 24) & 0x1f;
        let vlen = info & 0xffff;
        *hist.entry(kind).or_insert(0) += 1;
        let Some(extra) = btf::type_extra_len(kind, vlen) else {
            break;
        };
        cursor += 12 + extra;
    }
    hist
}

fn probe_real_freplace_on_classifier(classifier: &SchedClassifier, tc_name: &str) {
    let slot_name = honk_ebpf_common::ROUTING_SLOT_NAMES[0];
    let info = match classifier.info() {
        Ok(i) => i,
        Err(err) => {
            warn!(tc_name, error = %err, "[K5X-DIAG] freplace probe: classifier.info() failed");
            return;
        }
    };
    let Some(btf_id) = info.btf_id() else {
        warn!(
            tc_name,
            "[K5X-DIAG] freplace probe: TC program has no kernel btf_id"
        );
        return;
    };
    let targets = match routing::prepare_targets(classifier) {
        Ok(t) => {
            info!(
                tc_name,
                btf_id, "[K5X-DIAG] freplace probe: routing::prepare_targets() OK"
            );
            t
        }
        Err(err) => {
            warn!(
                tc_name,
                btf_id,
                error = %format_args!("{err:#}"),
                "[K5X-DIAG] freplace probe: routing::prepare_targets() FAILED"
            );
            return;
        }
    };
    // Build a trivial 2-insn EXT program matching `honk_route_slot_0` signature -> return 0.
    let target = &targets[0];
    let target_fd = match classifier.fd() {
        Ok(fd) => fd.as_fd().as_raw_fd(),
        Err(err) => {
            warn!(tc_name, error = %err, "[K5X-DIAG] freplace probe: classifier.fd() failed");
            return;
        }
    };
    let btf_bytes = target.btf_bytes();
    let btf_fd = match load_raw_btf_logged(&btf_bytes) {
        Ok(fd) => fd,
        Err((e, log)) => {
            warn!(
                tc_name,
                error = %fmt_errno(e),
                "[K5X-DIAG] freplace probe: BPF_BTF_LOAD for EXT failed"
            );
            log_verifier_chunks("FREPLACE-BTF", tc_name, &log);
            return;
        }
    };
    let insns = [mov64_imm(0, 0), exit_insn()];
    let functions = [bpf_func_info {
        insn_off: 0,
        type_id: target.function_id(),
    }];
    let license = b"GPL\0";
    let mut log = vec![0u8; FULL_LOG_BUF_SIZE];
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_3.prog_type = bpf_prog_type::BPF_PROG_TYPE_EXT as u32;
    attr.__bindgen_anon_3.insn_cnt = insns.len() as u32;
    attr.__bindgen_anon_3.insns = insns.as_ptr() as u64;
    attr.__bindgen_anon_3.license = license.as_ptr() as u64;
    attr.__bindgen_anon_3.prog_name = b"k5x_ext_probe\0\0\0".map(|b| b as libc::c_char);
    attr.__bindgen_anon_3.prog_btf_fd = btf_fd.as_raw_fd() as u32;
    attr.__bindgen_anon_3.func_info_rec_size = size_of::<bpf_func_info>() as u32;
    attr.__bindgen_anon_3.func_info = functions.as_ptr() as u64;
    attr.__bindgen_anon_3.func_info_cnt = functions.len() as u32;
    attr.__bindgen_anon_3.attach_btf_id = target.function_id();
    attr.__bindgen_anon_3.__bindgen_anon_1.attach_prog_fd = target_fd as u32;
    attr.__bindgen_anon_3.log_level = 1 | 4;
    attr.__bindgen_anon_3.log_size = log.len() as u32;
    attr.__bindgen_anon_3.log_buf = log.as_mut_ptr() as u64;

    let ext_load_res = match raw_bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr) {
        Ok(fd) => Ok(fd),
        Err(e) if e == libc::EINVAL && cstr_from_buf(&log).is_empty() => {
            // Linux 5.0/5.1 lacks BPF_LOG_STATS (4); retry with log_level=1.
            log.fill(0);
            attr.__bindgen_anon_3.log_level = 1;
            raw_bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr)
        }
        Err(e) => Err(e),
    };

    let ext_prog_fd = match ext_load_res {
        Ok(fd) => {
            let pinfo = prog_info_from_fd(fd.as_raw_fd()).ok();
            info!(
                tc_name,
                slot = slot_name,
                target_btf_id = target.function_id(),
                ext_prog_id = pinfo.map(|i| i.id),
                jited_len = pinfo.map(|i| i.jited_prog_len),
                "[K5X-DIAG] freplace probe: BPF_PROG_LOAD(BPF_PROG_TYPE_EXT) SUCCEEDED!"
            );
            fd
        }
        Err(e) => {
            warn!(
                tc_name,
                slot = slot_name,
                target_btf_id = target.function_id(),
                error = %fmt_errno(e),
                "[K5X-DIAG] freplace probe: BPF_PROG_LOAD(BPF_PROG_TYPE_EXT) FAILED!"
            );
            log_verifier_chunks("FREPLACE-LOAD", tc_name, &cstr_from_buf(&log));
            return;
        }
    };

    // Now test BPF_LINK_CREATE(EXT)
    let mut lattr: bpf_attr = unsafe { core::mem::zeroed() };
    lattr.link_create.__bindgen_anon_1.prog_fd = ext_prog_fd.as_raw_fd() as u32;
    lattr.link_create.__bindgen_anon_2.target_fd = target_fd as u32;
    lattr.link_create.__bindgen_anon_3.target_btf_id = target.function_id();
    lattr.link_create.attach_type = 0;
    match raw_bpf_fd(bpf_cmd::BPF_LINK_CREATE, &mut lattr) {
        Ok(_link_fd) => {
            info!(
                tc_name,
                slot = slot_name,
                "[K5X-DIAG] freplace probe: BPF_LINK_CREATE(BPF_PROG_TYPE_EXT) SUCCEEDED!"
            );
        }
        Err(e) => {
            warn!(
                tc_name,
                slot = slot_name,
                error = %fmt_errno(e),
                "[K5X-DIAG] freplace probe: BPF_LINK_CREATE(BPF_PROG_TYPE_EXT) FAILED!"
            );
        }
    }
}

fn diagnose_failed_ebpf_loader(obj: &[u8]) {
    let parsed = match aya_obj::Object::parse(obj) {
        Ok(o) => o,
        Err(err) => {
            warn!(error = %err, "[K5X-DIAG] Object::parse failed during load failure diag");
            return;
        }
    };
    // 1. Test raw object BTF load
    let obj_btf_fd = if let Some(ref btf) = parsed.btf {
        let bytes = btf.to_bytes();
        let hist = btf_kind_histogram(&bytes);
        info!(
            btf_bytes = bytes.len(),
            kind_histogram = ?hist,
            "[K5X-DIAG] raw honk-ebpf .BTF section stats"
        );
        match load_raw_btf_logged(&bytes) {
            Ok(fd) => {
                info!("[K5X-DIAG] raw honk-ebpf BPF_BTF_LOAD (unsanitized): OK");
                Some(fd)
            }
            Err((e, log)) => {
                warn!(
                    error = %fmt_errno(e),
                    "[K5X-DIAG] raw honk-ebpf BPF_BTF_LOAD (unsanitized): FAILED"
                );
                log_verifier_chunks("OBJ-BTF-RAW", "honk-ebpf", &log);
                None
            }
        }
    } else {
        warn!("[K5X-DIAG] honk-ebpf object has no .BTF section");
        None
    };

    // 2. Test creating every regular map individually to pinpoint exact failing map(s)
    for (name, map) in &parsed.maps {
        let Ok(mtype) = bpf_map_type::try_from(map.map_type()) else {
            warn!(map = %name, raw_type = map.map_type(), "[K5X-DIAG] unknown map type");
            continue;
        };
        if matches!(
            mtype,
            bpf_map_type::BPF_MAP_TYPE_ARRAY_OF_MAPS | bpf_map_type::BPF_MAP_TYPE_HASH_OF_MAPS
        ) {
            info!(
                map = %name,
                map_type = mtype as u32,
                "[K5X-DIAG] skipping map-of-maps in flat map probe (tested separately)"
            );
            continue;
        }
        let (btf_key, btf_val) = match map {
            aya_obj::Map::Btf(m) => (m.def.btf_key_type_id, m.def.btf_value_type_id),
            aya_obj::Map::Legacy(_) => (0, 0),
        };
        let use_btf = if btf_key != 0 || btf_val != 0 {
            obj_btf_fd.as_ref().map(|f| f.as_raw_fd())
        } else {
            None
        };
        let (probe_val_size, probe_max_entries) = match mtype {
            bpf_map_type::BPF_MAP_TYPE_SK_STORAGE => (map.value_size(), 0),
            bpf_map_type::BPF_MAP_TYPE_RINGBUF => (0, map.max_entries().max(4096)),
            _ => (map.value_size(), map.max_entries().max(1)),
        };
        let _ = probe_map_create(
            &format!("obj_map:{name}"),
            mtype,
            map.key_size(),
            probe_val_size,
            probe_max_entries,
            map.map_flags(),
            use_btf,
            btf_key,
            btf_val,
            None,
        );
    }
}

fn section_f_honk_ebpf_object_audit(obj: &[u8], kernel_btf: Option<&(Vec<u8>, aya::Btf)>) {
    info!(
        "[K5X-DIAG] --- Section F: Embedded honk-ebpf Full Object, Map & Per-Program Verifier Audit ---"
    );

    // 1. Parse ELF inventory
    match aya_obj::Object::parse(obj) {
        Ok(parsed) => {
            let btf_info = parsed.btf.as_ref().map(|b| {
                let bytes = b.to_bytes();
                (bytes.len(), btf_kind_histogram(&bytes))
            });
            let prog_names: Vec<&str> = parsed.programs.keys().map(String::as_str).collect();
            let map_names: Vec<String> = parsed
                .maps
                .iter()
                .map(|(n, m)| {
                    format!(
                        "{n}(t={},k={},v={},max={},fl={:#x})",
                        m.map_type(),
                        m.key_size(),
                        m.value_size(),
                        m.max_entries(),
                        m.map_flags()
                    )
                })
                .collect();
            info!(
                elf_bytes = obj.len(),
                map_count = parsed.maps.len(),
                prog_count = parsed.programs.len(),
                btf_bytes = btf_info.as_ref().map(|(l, _)| *l),
                btf_kind_hist = ?btf_info.as_ref().map(|(_, h)| h),
                "[K5X-DIAG] honk-ebpf ELF summary"
            );
            debug!(maps = ?map_names, "[K5X-DIAG] honk-ebpf ELF maps");
            debug!(progs = ?prog_names, "[K5X-DIAG] honk-ebpf ELF programs");
        }
        Err(err) => {
            warn!(error = %err, "[K5X-DIAG] aya_obj::Object::parse(obj) FAILED");
            return;
        }
    }

    // 2. Load isolated Ebpf object (NO pins, zero side effects)
    let dae_param = DaeParam {
        tproxy_port: 12345u16.to_be() as u32,
        dae0_ifindex: 1,
        wan_ifindex: 0,
        dae0peer_mac: [0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
        use_redirect_peer: 0,
        has_bpf_get_current_task: 1,
        dae_socket_mark: honk_outbound::util::bypass_mark(),
        control_plane_pid: std::process::id(),
        tcp_daens_netns_id: 0,
        local_ip: 0,
        ..Default::default()
    };
    let wan_ifindex = 0u32;
    let dae0peer_ifindex = 1u32;
    let dummy_cookie = 1u64;
    let ipv6_avail = 1u8;

    let pname_offsets = kernel_btf.and_then(|(kdata, _)| process_name::detect(kdata));
    let rt_offsets = kernel_btf.and_then(|(kdata, _)| receive_trace::detect(kdata));

    let mut loader = EbpfLoader::new();
    loader
        .verifier_log_level(VerifierLogLevel::DEBUG | VerifierLogLevel::STATS)
        .override_global("PARAM", &dae_param, true)
        .override_global("WAN_IFINDEX", &wan_ifindex, true)
        .override_global("DAE0PEER_IFINDEX", &dae0peer_ifindex, true)
        .override_global("TCP_DAENS_NETNS_COOKIE", &dummy_cookie, true)
        .override_global("IPV6_SOCKETS_AVAILABLE", &ipv6_avail, true);
    if let Some((_, kbtf)) = kernel_btf {
        loader.btf(kbtf);
    }
    if let Some(ref offsets) = pname_offsets {
        loader
            .override_global("TASK_MM_OFFSET", &offsets.task_mm, true)
            .override_global("MM_ARG_START_OFFSET", &offsets.mm_arg_start, true);
    }
    if let Some(ref rt) = rt_offsets {
        rt.configure(&mut loader);
    }

    let load_start = Instant::now();
    let mut bpf = match loader.load(obj) {
        Ok(b) => {
            info!(
                elapsed_ms = load_start.elapsed().as_millis() as u64,
                "[K5X-DIAG] isolated EbpfLoader::load(honk-ebpf): SUCCEEDED"
            );
            b
        }
        Err(err) => {
            warn!(
                elapsed_ms = load_start.elapsed().as_millis() as u64,
                error = %err,
                error_debug = ?err,
                "[K5X-DIAG] isolated EbpfLoader::load(honk-ebpf): FAILED — running per-map & BTF breakdown"
            );
            diagnose_failed_ebpf_loader(obj);
            return;
        }
    };

    // 3. Dry-run verifier load of EVERY program in honk-ebpf (never stop at first failure!)
    let is_compat = super::layout::detect_compat_layout(obj)
        .ok()
        .flatten()
        .is_some();
    info!(
        is_compat,
        "[K5X-DIAG] Section F per-program verifier audit starting"
    );
    let mut freplace_tested = false;

    // 3a. CgroupSock programs
    let cg_sock_names: &[&str] = if is_compat {
        &["tproxy_wan_cg_sock_create_comm"]
    } else {
        &[
            "tproxy_wan_cg_sock_create",
            "tproxy_wan_cg_sock_create_comm",
        ]
    };
    for name in cg_sock_names {
        let t0 = Instant::now();
        match bpf
            .program_mut(name)
            .map(TryInto::<&mut CgroupSock>::try_into)
        {
            Some(Ok(p)) => match p.load() {
                Ok(()) => log_loaded_prog_ok("CGROUP_SOCK", name, p.info().ok(), t0),
                Err(err) => log_loaded_prog_err("CGROUP_SOCK", name, &err, t0),
            },
            other => {
                warn!(name, result = ?other.map(|r| r.is_ok()), "[K5X-DIAG] missing/wrong type")
            }
        }
    }

    // 3b. CgroupSockAddr programs
    let cg_addr_names: &[&str] = if is_compat {
        &[
            "tproxy_wan_cg_connect4_comm",
            "tproxy_wan_cg_connect6_comm",
            "tproxy_wan_cg_sendmsg4_comm",
            "tproxy_wan_cg_sendmsg6_comm",
        ]
    } else {
        &[
            "tproxy_wan_cg_connect4",
            "tproxy_wan_cg_connect4_comm",
            "tproxy_wan_cg_connect6",
            "tproxy_wan_cg_connect6_comm",
            "tproxy_wan_cg_sendmsg4",
            "tproxy_wan_cg_sendmsg4_comm",
            "tproxy_wan_cg_sendmsg6",
            "tproxy_wan_cg_sendmsg6_comm",
        ]
    };
    for name in cg_addr_names {
        let t0 = Instant::now();
        match bpf
            .program_mut(name)
            .map(TryInto::<&mut CgroupSockAddr>::try_into)
        {
            Some(Ok(p)) => match p.load() {
                Ok(()) => log_loaded_prog_ok("CGROUP_SOCK_ADDR", name, p.info().ok(), t0),
                Err(err) => log_loaded_prog_err("CGROUP_SOCK_ADDR", name, &err, t0),
            },
            other => {
                warn!(name, result = ?other.map(|r| r.is_ok()), "[K5X-DIAG] missing/wrong type")
            }
        }
    }

    // 3c. SockOps (honk_tcp_passive)
    {
        let name = "honk_tcp_passive";
        let t0 = Instant::now();
        match bpf.program_mut(name).map(TryInto::<&mut SockOps>::try_into) {
            Some(Ok(p)) => match p.load() {
                Ok(()) => log_loaded_prog_ok("SOCK_OPS", name, p.info().ok(), t0),
                Err(err) => log_loaded_prog_err("SOCK_OPS", name, &err, t0),
            },
            other => {
                warn!(name, result = ?other.map(|r| r.is_ok()), "[K5X-DIAG] missing/wrong type")
            }
        }
    }

    // 3d. SkLookup (tproxy_sk_lookup) — only present in modern object
    if !is_compat {
        let name = "tproxy_sk_lookup";
        let t0 = Instant::now();
        match bpf
            .program_mut(name)
            .map(TryInto::<&mut SkLookup>::try_into)
        {
            Some(Ok(p)) => match p.load() {
                Ok(()) => log_loaded_prog_ok("SK_LOOKUP", name, p.info().ok(), t0),
                Err(err) => log_loaded_prog_err("SK_LOOKUP", name, &err, t0),
            },
            other => {
                warn!(name, result = ?other.map(|r| r.is_ok()), "[K5X-DIAG] missing/wrong type")
            }
        }
    }

    // 3e. All TC SchedClassifier programs (dae0, dae0peer, and all 8 WAN/LAN L2/L3 variants)
    for (name, has_routing_slots) in [
        ("dae0_ingress", false),
        ("dae0peer_ingress", false),
        ("wan_ingress_l2", false),
        ("wan_ingress_l3", false),
        ("lan_egress_l2", false),
        ("lan_egress_l3", false),
        ("wan_egress_l2", true),
        ("wan_egress_l3", true),
        ("lan_ingress_l2", true),
        ("lan_ingress_l3", true),
    ] {
        let t0 = Instant::now();
        match bpf
            .program_mut(name)
            .map(TryInto::<&mut SchedClassifier>::try_into)
        {
            Some(Ok(p)) => match p.load() {
                Ok(()) => {
                    log_loaded_prog_ok("SCHED_CLS", name, p.info().ok(), t0);
                    if !is_compat && has_routing_slots && !freplace_tested {
                        freplace_tested = true;
                        probe_real_freplace_on_classifier(p, name);
                    }
                }
                Err(err) => log_loaded_prog_err("SCHED_CLS", name, &err, t0),
            },
            other => {
                warn!(name, result = ?other.map(|r| r.is_ok()), "[K5X-DIAG] missing/wrong type")
            }
        }
    }

    // 3e-compat. All 10 compat-5x tail-call continuation stages + TGID SK_STORAGE + JIT routing probes
    if is_compat {
        for name in honk_ebpf_common::COMPAT_STAGE_PROGRAM_NAMES {
            let t0 = Instant::now();
            match bpf
                .program_mut(name)
                .map(TryInto::<&mut SchedClassifier>::try_into)
            {
                Some(Ok(p)) => match p.load() {
                    Ok(()) => log_loaded_prog_ok("SCHED_CLS_COMPAT_STAGE", name, p.info().ok(), t0),
                    Err(err) => log_loaded_prog_err("SCHED_CLS_COMPAT_STAGE", name, &err, t0),
                },
                other => {
                    warn!(name, result = ?other.map(|r| r.is_ok()), "[K5X-DIAG] missing/wrong compat stage")
                }
            }
        }
        probe_compat_socket_identity_tgid_update(&bpf);
        if let Ok(Some(offsets)) = super::layout::detect_compat_layout(obj) {
            probe_compat_tailcall_routing_jit(&bpf, offsets);
        }
    }

    // 3f. Receive trace programs (fentry/fexit & ARM64 kprobe/kretprobe)
    if let Some((_, kbtf)) = kernel_btf {
        for (name, target) in [
            ("honk_udp_receive_enter", "udp_recvmsg"),
            ("honk_udp6_receive_enter", "udpv6_recvmsg"),
        ] {
            let t0 = Instant::now();
            if let Some(Ok(p)) = bpf.program_mut(name).map(TryInto::<&mut FEntry>::try_into) {
                match p.load(target, kbtf) {
                    Ok(()) => log_loaded_prog_ok("FENTRY", name, p.info().ok(), t0),
                    Err(err) => log_loaded_prog_err("FENTRY", name, &err, t0),
                }
            }
        }
        for (name, target) in [
            ("honk_udp_receive_candidate", "__skb_recv_udp"),
            ("honk_udp_receive_exit", "udp_recvmsg"),
            ("honk_udp6_receive_exit", "udpv6_recvmsg"),
        ] {
            let t0 = Instant::now();
            if let Some(Ok(p)) = bpf.program_mut(name).map(TryInto::<&mut FExit>::try_into) {
                match p.load(target, kbtf) {
                    Ok(()) => log_loaded_prog_ok("FEXIT", name, p.info().ok(), t0),
                    Err(err) => log_loaded_prog_err("FEXIT", name, &err, t0),
                }
            }
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        for name in [
            "honk_udp_receive_candidate_krp",
            "honk_udp_receive_enter_kp",
            "honk_udp_receive_exit_krp",
            "honk_udp6_receive_enter_kp",
            "honk_udp6_receive_exit_krp",
        ] {
            let t0 = Instant::now();
            if let Some(Ok(p)) = bpf.program_mut(name).map(TryInto::<&mut KProbe>::try_into) {
                match p.load() {
                    Ok(()) => log_loaded_prog_ok("KPROBE_ARM64", name, p.info().ok(), t0),
                    Err(err) => log_loaded_prog_err("KPROBE_ARM64", name, &err, t0),
                }
            }
        }
    }

    drop(bpf);
    info!("[K5X-DIAG] isolated honk-ebpf audit object dropped cleanly");
}

fn probe_compat_socket_identity_tgid_update(bpf: &aya::Ebpf) {
    let Some(map) = bpf.map("SOCKET_IDENTITY") else {
        warn!("[K5X-DIAG] compat-5x SOCKET_IDENTITY map missing during TGID probe");
        return;
    };
    let map_fd = super::super::common::syscall::map_raw_fd(map);
    let sock = match socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None) {
        Ok(s) => s,
        Err(err) => {
            warn!(error = %err, "[K5X-DIAG] compat-5x TGID probe socket creation failed");
            return;
        }
    };
    let key: i32 = sock.as_raw_fd();
    let expected = honk_ebpf_common::SocketIdentity {
        pid: std::process::id(),
        pname: *b"honk-core\0\0\0\0\0\0\0",
    };
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_2.map_fd = map_fd as u32;
    attr.__bindgen_anon_2.key = (&key as *const i32) as u64;
    attr.__bindgen_anon_2.__bindgen_anon_1.value =
        (&expected as *const honk_ebpf_common::SocketIdentity) as u64;
    attr.__bindgen_anon_2.flags = 0;
    if let Err(err) = raw_bpf_unit(bpf_cmd::BPF_MAP_UPDATE_ELEM, &mut attr) {
        warn!(
            error = %fmt_errno(err),
            "[K5X-DIAG] compat-5x SOCKET_IDENTITY userspace TGID update probe: FAILED"
        );
        return;
    }
    let mut readback = honk_ebpf_common::SocketIdentity {
        pid: 0,
        pname: [0u8; 16],
    };
    let mut lattr: bpf_attr = unsafe { core::mem::zeroed() };
    lattr.__bindgen_anon_2.map_fd = map_fd as u32;
    lattr.__bindgen_anon_2.key = (&key as *const i32) as u64;
    lattr.__bindgen_anon_2.__bindgen_anon_1.value =
        (&mut readback as *mut honk_ebpf_common::SocketIdentity) as u64;
    match raw_bpf_unit(bpf_cmd::BPF_MAP_LOOKUP_ELEM, &mut lattr) {
        Ok(_) if readback.pid == expected.pid => {
            info!(
                tgid = readback.pid,
                "[K5X-DIAG] compat-5x SOCKET_IDENTITY userspace TGID update+lookup probe: OK"
            );
        }
        Ok(_) => {
            warn!(
                expected = expected.pid,
                actual = readback.pid,
                "[K5X-DIAG] compat-5x SOCKET_IDENTITY userspace TGID lookup mismatch"
            );
        }
        Err(err) => {
            warn!(
                error = %fmt_errno(err),
                "[K5X-DIAG] compat-5x SOCKET_IDENTITY userspace TGID lookup probe: FAILED"
            );
        }
    }
}

fn probe_compat_tailcall_routing_jit(bpf: &aya::Ebpf, offsets: super::layout::CompatPacketOffsets) {
    let Some(pkt_map) = bpf.map("PKT_SCRATCH_KEY") else {
        warn!("[K5X-DIAG] compat-5x JIT probe: PKT_SCRATCH_KEY missing");
        return;
    };
    let Some(stage_map) = bpf.map(honk_ebpf_common::COMPAT_STAGE_PROGS_NAME) else {
        warn!("[K5X-DIAG] compat-5x JIT probe: COMPAT_STAGE_PROGS missing");
        return;
    };
    let Some(lpm_fd) = probe_map_create(
        "jit_probe_lpm",
        bpf_map_type::BPF_MAP_TYPE_LPM_TRIE,
        20,
        size_of::<honk_ebpf_common::DomainRouting>() as u32,
        1,
        BPF_F_NO_PREALLOC,
        None,
        0,
        0,
        None,
    ) else {
        warn!("[K5X-DIAG] compat-5x JIT probe: dummy LPM map create failed");
        return;
    };
    let Some(dom_fd) = probe_map_create(
        "jit_probe_domain",
        bpf_map_type::BPF_MAP_TYPE_HASH,
        16,
        size_of::<honk_ebpf_common::DomainRouting>() as u32,
        1,
        BPF_F_NO_PREALLOC,
        None,
        0,
        0,
        None,
    ) else {
        warn!("[K5X-DIAG] compat-5x JIT probe: dummy domain map create failed");
        return;
    };
    let plan = crate::control::routing_matcher::RoutingPushPlan::diagnostic_probe();
    let fds = crate::control::routing_matcher::codegen::RoutingMapFds {
        destination_v4: lpm_fd.as_raw_fd(),
        destination_v6: lpm_fd.as_raw_fd(),
        source_v4: lpm_fd.as_raw_fd(),
        source_v6: lpm_fd.as_raw_fd(),
        mac: lpm_fd.as_raw_fd(),
        domain: dom_fd.as_raw_fd(),
    };
    let tc_fds = crate::control::routing_matcher::codegen::TailCallRoutingFds {
        pkt_scratch_map: super::super::common::syscall::map_raw_fd(pkt_map),
        stage_prog_array: super::super::common::syscall::map_raw_fd(stage_map),
        input_offset: offsets.input_offset,
        output_offset: offsets.output_offset,
        status_offset: offsets.status_offset,
        cont_offset: offsets.cont_offset,
    };
    let bytecode = match crate::control::routing_matcher::codegen::emit_tailcall_routing_program(
        &plan, fds, tc_fds,
    ) {
        Ok(b) => b,
        Err(err) => {
            warn!(error = %format_args!("{err:#}"), "[K5X-DIAG] compat-5x JIT probe emit failed");
            return;
        }
    };
    match routing::load_tailcall_routing_program("k5x_diag_probe", &bytecode) {
        Ok(fd) => {
            let pinfo = prog_info_from_fd(fd.as_raw_fd()).ok();
            info!(
                insns = bytecode.insns.len(),
                prog_id = pinfo.map(|i| i.id),
                xlated_bytes = pinfo.map(|i| i.xlated_prog_len),
                jited_bytes = pinfo.map(|i| i.jited_prog_len),
                "[K5X-DIAG] compat-5x JIT tail-call routing SCHED_CLS verifier probe: OK!"
            );
        }
        Err(err) => {
            warn!(
                error = %format_args!("{err:#}"),
                "[K5X-DIAG] compat-5x JIT tail-call routing SCHED_CLS verifier probe: FAILED"
            );
        }
    }
}

fn log_loaded_prog_ok(
    kind: &str,
    name: &str,
    info: Option<aya::programs::ProgramInfo>,
    started: Instant,
) {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if let Some(pinfo) = info {
        info!(
            kind,
            program = name,
            prog_id = pinfo.id(),
            btf_id = ?pinfo.btf_id(),
            xlated_bytes = pinfo.size_translated(),
            jited_bytes = pinfo.size_jitted(),
            elapsed_ms,
            "[K5X-DIAG] VERIFIER OK"
        );
    } else {
        info!(kind, program = name, elapsed_ms, "[K5X-DIAG] VERIFIER OK");
    }
}

fn log_loaded_prog_err(
    kind: &str,
    name: &str,
    error: &aya::programs::ProgramError,
    started: Instant,
) {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    warn!(
        kind,
        program = name,
        elapsed_ms,
        error_summary = %error,
        "[K5X-DIAG] VERIFIER FAILED"
    );
    if let aya::programs::ProgramError::LoadError {
        io_error,
        verifier_log,
    } = error
    {
        warn!(
            kind,
            program = name,
            raw_os_error = ?io_error.raw_os_error(),
            io_error = %io_error,
            "[K5X-DIAG] LoadError syscall detail"
        );
        log_verifier_chunks(kind, name, &verifier_log.to_string());
    }
}

/// Helper to check whether a BTF function symbol exists (re-used by unit tests).
#[cfg(test)]
mod tests {
    use super::*;
    use aya_obj::btf::Btf as AyaBtf;

    #[test]
    fn minimal_btf_builders_parse_cleanly() {
        let spin = minimal_btf_with_spin_lock();
        let parsed = btf::Btf::parse(&spin).expect("spin_lock BTF must parse");
        assert_eq!(
            parsed.sized_member_offset("bpf_spin_lock", "val", 4),
            Some(0)
        );
        assert_eq!(parsed.sized_member_offset("locked_val", "data", 4), Some(4));

        let desc = minimal_btf_with_u32_and_struct();
        let parsed = btf::Btf::parse(&desc).expect("descriptor BTF must parse");
        assert_eq!(
            parsed.sized_member_offset("RoutingPolicyDescriptor", "generation", 8),
            Some(offset_of!(RoutingPolicyDescriptor, generation) as u32)
        );
        assert!(AyaBtf::parse(&desc, Default::default()).is_ok());

        let synth = synthetic_freplace_btf();
        assert!(btf::Btf::parse(&synth).is_some());
        assert!(AyaBtf::parse(&synth, Default::default()).is_ok());
    }

    #[test]
    fn btf_kind_histogram_counts_types() {
        let desc = minimal_btf_with_u32_and_struct();
        let hist = btf_kind_histogram(&desc);
        assert_eq!(hist.get(&1), Some(&2)); // 2 INTs (u32, u64)
        assert_eq!(hist.get(&4), Some(&1)); // 1 STRUCT
    }
}
