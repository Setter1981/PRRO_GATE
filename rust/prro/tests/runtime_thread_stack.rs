//! The runtime the binary runs on gives its threads a stack larger than tokio's 2 MiB default
//! (`runtime::async_runtime::THREAD_STACK_BYTES`).
//!
//! The gateway that goes to sites is a debug build, the write path runs on the runtime's
//! worker threads and the signing on its blocking-pool threads, and a stack overflow there
//! aborts the whole gateway. Each test below builds the runtime with the same function
//! `main.rs` uses for every subcommand and for the Windows service, then uses about 3 MiB of
//! stack on one of its threads: more than tokio's default holds, comfortably less than the
//! configured size.
//!
//! This file is a test binary of its own ON PURPOSE: when the stack is too small the thread
//! overflows, and Rust ABORTS the process ("has overflowed its stack", SIGABRT) — it cannot be
//! caught as a panic. Kept apart, a failure takes down only this binary, never other tests.

use prro::runtime::async_runtime::{self, THREAD_STACK_BYTES};

const MIB: usize = 1024 * 1024;
/// tokio's stack for the threads it starts when none is configured.
const TOKIO_DEFAULT_STACK_BYTES: usize = 2 * MIB;
/// The stack one test uses, measured from the top of the task down.
const DEMAND_BYTES: usize = 3 * MIB;
/// The distance kept from both limits: debug frames carry some bytes of their own beyond the
/// buffer, and the thread has its own frames above the task.
const MARGIN_BYTES: usize = MIB / 2;
/// The buffer each level of the recursion keeps on the stack.
const FRAME_BYTES: usize = 16 * 1024;
/// Levels needed for the demand, from the frame size.
const DEPTH: usize = DEMAND_BYTES / FRAME_BYTES;

// The demand sits between the two limits with the margin on both sides; if the configured
// size is ever lowered toward tokio's default, this stops compiling rather than test nothing.
const _: () = assert!(TOKIO_DEFAULT_STACK_BYTES + MARGIN_BYTES <= DEMAND_BYTES);
const _: () = assert!(DEMAND_BYTES + MARGIN_BYTES <= THREAD_STACK_BYTES);

/// One level of the recursion: a `FRAME_BYTES` buffer that stays live across the call below
/// it, so every level holds its own bytes in any build. Returns how far below `top` the
/// deepest buffer lies.
#[inline(never)]
fn descend(depth: usize, top: usize) -> usize {
    let mut frame = [0u8; FRAME_BYTES];
    std::hint::black_box(&mut frame);
    let used = if depth == 0 {
        top.abs_diff(frame.as_ptr() as usize)
    } else {
        descend(depth - 1, top)
    };
    std::hint::black_box(&frame);
    used
}

/// Runs on a runtime thread: checks that it is not the test's own thread (`caller`), then
/// uses `DEMAND_BYTES` of stack.
fn use_the_stack_on_a_runtime_thread(caller: std::thread::ThreadId) -> usize {
    assert_ne!(
        std::thread::current().id(),
        caller,
        "the work must run on a thread the runtime started, not the test's own"
    );
    let top = 0u8;
    let top = std::hint::black_box(std::ptr::addr_of!(top)) as usize;
    descend(DEPTH, top)
}

fn assert_used_more_than_tokio_default(used: usize) {
    // Measured, not assumed: what the thread used is more than tokio's default could hold,
    // so on a 2 MiB thread this work overflows.
    assert!(
        used >= TOKIO_DEFAULT_STACK_BYTES + MARGIN_BYTES,
        "the recursion used {used} bytes of stack; expected at least {}",
        TOKIO_DEFAULT_STACK_BYTES + MARGIN_BYTES
    );
    assert!(
        used + MARGIN_BYTES <= THREAD_STACK_BYTES,
        "the recursion used {used} bytes of stack; too close to the configured {THREAD_STACK_BYTES}"
    );
}

/// The write path: an ingress request is a task on a worker thread.
#[test]
fn a_task_on_a_worker_thread_can_use_more_stack_than_tokios_default() {
    let runtime = async_runtime::build().expect("the runtime is built");
    let caller = std::thread::current().id();
    let task = runtime.spawn(async move { use_the_stack_on_a_runtime_thread(caller) });
    let used = runtime
        .block_on(task)
        .expect("the task on the worker thread ends");
    assert_used_more_than_tokio_default(used);
}

/// The signing: `spawn_blocking` on the runtime's blocking pool.
#[test]
fn a_blocking_task_can_use_more_stack_than_tokios_default() {
    let runtime = async_runtime::build().expect("the runtime is built");
    let caller = std::thread::current().id();
    let task = runtime.spawn_blocking(move || use_the_stack_on_a_runtime_thread(caller));
    let used = runtime.block_on(task).expect("the blocking task ends");
    assert_used_more_than_tokio_default(used);
}
