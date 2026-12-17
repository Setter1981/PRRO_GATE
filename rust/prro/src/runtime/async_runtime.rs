//! The one tokio runtime the binary runs on (`main.rs`: every subcommand, and the Windows
//! service's `prro service run`), built in one place so both get the same threads.

/// Stack size of every thread the runtime starts: its worker threads, which run the write
/// path (a receipt: ingress → `run_staged` → the stages) and the supervisor loops, and its
/// blocking-pool threads, which run the signing (`spawn_blocking` in `crypto::in_process`).
///
/// Why it is set: tokio's default is 2 MiB, and a stack overflow is not an error anything
/// can answer — it aborts the whole gateway on a cash register. The gateway that goes to
/// sites is a debug build, and debug frames are large: the deepest write path measured (a
/// sale whose send never left, re-issued offline as the first document of an offline
/// session — `run_staged` three levels deep) passed on a 1 MiB thread and overflowed at
/// 768 KiB. 4 MiB is about 4x that need.
///
/// Why not more: it is address space reserved per thread (the pages are committed only as
/// the stack reaches them), but the gateway is also built 32-bit for old Windows, where
/// every thread's reservation comes out of a 2 GiB address space and the blocking pool may
/// hold many threads. 8 MiB would spend that twice as fast for no measured need.
pub const THREAD_STACK_BYTES: usize = 4 * 1024 * 1024;

/// The multi-thread runtime: tokio's default worker count, every driver on, and
/// [`THREAD_STACK_BYTES`] for each thread it starts.
pub fn build() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(THREAD_STACK_BYTES)
        .build()
}
