pub(crate) mod btf;
pub(crate) mod syscall;

use aya::programs::{CgroupSock, CgroupSockAddr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PnameCaptureMode {
    Argv0,
    Comm,
}

/// Load the actual selected capture pair before attaching either program.
pub(crate) fn load_pair(bpf: &mut aya::Ebpf, sock_name: &str, sock_addr_name: &str) -> bool {
    let sock_ok = match bpf.program_mut(sock_name) {
        Some(program) => match TryInto::<&mut CgroupSock>::try_into(program) {
            Ok(program) => match program.load() {
                Ok(()) => true,
                Err(err) => {
                    tracing::warn!(
                        program = sock_name,
                        error = %err,
                        "[K5X-DIAG] process_name load_pair CgroupSock load failed"
                    );
                    false
                }
            },
            Err(err) => {
                tracing::warn!(program = sock_name, error = %err, "[K5X-DIAG] load_pair wrong prog type");
                false
            }
        },
        None => {
            tracing::warn!(program = sock_name, "[K5X-DIAG] load_pair program missing");
            false
        }
    };
    if !sock_ok {
        return false;
    }
    match bpf.program_mut(sock_addr_name) {
        Some(program) => match TryInto::<&mut CgroupSockAddr>::try_into(program) {
            Ok(program) => match program.load() {
                Ok(()) => true,
                Err(err) => {
                    tracing::warn!(
                        program = sock_addr_name,
                        error = %err,
                        "[K5X-DIAG] process_name load_pair CgroupSockAddr load failed"
                    );
                    false
                }
            },
            Err(err) => {
                tracing::warn!(program = sock_addr_name, error = %err, "[K5X-DIAG] load_pair wrong prog type");
                false
            }
        },
        None => {
            tracing::warn!(program = sock_addr_name, "[K5X-DIAG] load_pair program missing");
            false
        }
    }
}
