#![recursion_limit = "256"]

use clap::Parser;
use honk_core::Cli;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;
use tokio::runtime::{Builder, Runtime};

/// musl's stock malloc is slow under contention; route all Rust
/// allocations through jemalloc in the shipped binary.
#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Keep the gateway's RSS high-water mark accountable at base-page
/// granularity: with transparent huge pages, the allocator's page-granular
/// returns to the OS stay backed in 2 MiB units.
#[cfg(all(feature = "jemalloc", target_os = "linux"))]
fn disable_transparent_huge_pages() -> std::io::Result<()> {
    // SAFETY: prctl receives fixed integer arguments and no pointers.
    let result = unsafe {
        libc::prctl(
            libc::PR_SET_THP_DISABLE,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn build_runtime(worker_threads: Option<&str>) -> std::io::Result<Runtime> {
    let mut builder = Builder::new_multi_thread();
    builder
        .enable_all()
        // Poll more often, leaving space in the 256-task local queue when busy.
        .event_interval(31)
        .max_io_events_per_tick(256)
        .max_io_events_per_busy_tick(32)
        // Reuse blocking threads across periodic maintenance and telemetry reads.
        .thread_keep_alive(Duration::from_secs(60));
    // Otherwise Tokio honors TOKIO_WORKER_THREADS and available_parallelism().
    if let Some(n) = worker_threads.and_then(|value| value.parse::<NonZeroUsize>().ok()) {
        builder.worker_threads(n.get());
    }
    builder.build()
}

fn block_on_worker<F, T>(runtime: &Runtime, future: F) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>> + Send + 'static,
    T: Send + 'static,
{
    runtime.block_on(runtime.spawn(future))?
}

fn ensure_android_ca_certs_env() {
    let cert_dir = std::env::var_os("SSL_CERT_DIR");
    if let Some(file) = std::env::var_os("SSL_CERT_FILE") {
        if Path::new(&file).is_dir() {
            if cert_dir.is_none() {
                unsafe { std::env::set_var("SSL_CERT_DIR", &file) };
            }
            unsafe { std::env::remove_var("SSL_CERT_FILE") };
        }
    } else if cert_dir.is_none() {
        for dir in [
            "/apex/com.android.conscrypt/cacerts",
            "/system/etc/security/cacerts",
        ] {
            if Path::new(dir).is_dir() {
                unsafe { std::env::set_var("SSL_CERT_DIR", dir) };
                break;
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    honk_core::record_startup_args(std::env::args_os().skip(1).collect());
    ensure_android_ca_certs_env();

    #[cfg(all(feature = "jemalloc", target_os = "linux"))]
    disable_transparent_huge_pages()?;

    let cli = Cli::parse();
    if cli.command.is_some() {
        // The delay command needs I/O and timers, but no worker pool.
        return Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(honk_core::handle_clash_command(&cli));
    }
    if cli.test_config {
        return cli.check_config();
    }

    let runtime = build_runtime(std::env::var("HONK_WORKER_THREADS").ok().as_deref())?;
    block_on_worker(&runtime, async_main(cli))
}

async fn async_main(cli: Cli) -> anyhow::Result<()> {
    // Mirror fatal failures through tracing: the anyhow return only reaches
    // stderr, but deployments commonly collect just the log file.
    let result = honk_core::run(cli).await;
    if let Err(error) = &result {
        tracing::error!("fatal error, shutting down: {error:#}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_or_invalid_worker_override_keeps_tokio_default() {
        let expected = Builder::new_multi_thread()
            .build()
            .unwrap()
            .metrics()
            .num_workers();
        for value in [None, Some("0"), Some("invalid")] {
            let runtime = build_runtime(value).unwrap();
            assert_eq!(runtime.metrics().num_workers(), expected, "{value:?}");
        }
    }

    #[test]
    fn worker_override_is_not_capped() {
        let runtime = build_runtime(Some("8")).unwrap();
        assert_eq!(runtime.metrics().num_workers(), 8);
    }

    #[test]
    fn top_level_future_runs_on_a_runtime_worker() {
        let caller = std::thread::current().id();
        let runtime = build_runtime(Some("1")).unwrap();
        assert_eq!(runtime.metrics().num_workers(), 1);

        let worker = block_on_worker(&runtime, async {
            Ok::<_, anyhow::Error>(std::thread::current().id())
        })
        .unwrap();

        assert_ne!(caller, worker);
    }

    #[cfg(unix)]
    #[test]
    fn one_worker_drives_timer_and_local_io() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let runtime = build_runtime(Some("1")).unwrap();
        block_on_worker(&runtime, async {
            let (mut writer, mut reader) = tokio::net::unix::pipe::pipe()?;
            let send = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1)).await;
                writer.write_u8(42).await
            });
            let received = reader.read_u8().await;
            send.await??;
            assert_eq!(received?, 42);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn explicit_runtime_keeps_time_and_io_enabled() {
        let runtime = build_runtime(None).unwrap();

        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let client = tokio::spawn(async move { tokio::net::TcpStream::connect(address).await });
            let (_, peer) = listener.accept().await.unwrap();
            assert_eq!(peer.ip(), address.ip());
            client.await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        });
    }
}
