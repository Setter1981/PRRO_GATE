//! EXPERIMENT: hammers the standard library's Mutex (lock / try_lock / Condvar) from many
//! threads and checks that never two threads are inside at once and no increment is lost.
//! Run on the old Windows the stand-in for `TryAcquireSRWLockExclusive` is meant for.
//!
//!   lock-stress.exe [seconds, default 30]
//!
//! Exit code 0 = everything added up; 1 = a violation.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

extern "C" {
    static prro_vista_shim_fallback_used: i32;
}

const THREADS: usize = 16;

fn main() {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let deadline = Instant::now() + Duration::from_secs(secs);

    // Part 1: one lock, sixteen threads, half of the attempts by try_lock.
    let lock = Arc::new(Mutex::new(0u64));
    let inside = Arc::new(AtomicBool::new(false));
    let violations = Arc::new(AtomicU64::new(0));
    let try_ok = Arc::new(AtomicU64::new(0));
    let try_busy = Arc::new(AtomicU64::new(0));
    let mut workers = Vec::new();
    for t in 0..THREADS {
        let (lock, inside, violations) = (lock.clone(), inside.clone(), violations.clone());
        let (try_ok, try_busy) = (try_ok.clone(), try_busy.clone());
        workers.push(std::thread::spawn(move || {
            let mut mine = 0u64;
            let mut i = t as u64;
            while Instant::now() < deadline {
                for _ in 0..1000 {
                    i += 1;
                    let guard = if i % 2 == 0 {
                        match lock.try_lock() {
                            Ok(g) => {
                                try_ok.fetch_add(1, Ordering::Relaxed);
                                Some(g)
                            }
                            Err(_) => {
                                try_busy.fetch_add(1, Ordering::Relaxed);
                                None
                            }
                        }
                    } else {
                        Some(lock.lock().unwrap())
                    };
                    if let Some(mut g) = guard {
                        if inside.swap(true, Ordering::SeqCst) {
                            violations.fetch_add(1, Ordering::SeqCst);
                        }
                        *g += 1;
                        mine += 1;
                        if i % 64 == 0 {
                            std::thread::yield_now();
                        }
                        inside.store(false, Ordering::SeqCst);
                    }
                }
            }
            mine
        }));
    }

    // Part 2: a queue of one, handed over with a Condvar; the taker gets its lock by try_lock,
    // so a wait on a lock taken that way and a wake-up of a waiter behind it are both driven.
    let slot = Arc::new((Mutex::new(0u64), Condvar::new()));
    let handed = Arc::new(AtomicU64::new(0));
    let taken = Arc::new(AtomicU64::new(0));
    let giver = {
        let (slot, handed) = (slot.clone(), handed.clone());
        std::thread::spawn(move || {
            while Instant::now() < deadline {
                let (m, cv) = &*slot;
                let mut g = m.lock().unwrap();
                while *g != 0 {
                    let (next, _) = cv.wait_timeout(g, Duration::from_millis(50)).unwrap();
                    g = next;
                    if Instant::now() >= deadline {
                        return;
                    }
                }
                *g = 1;
                handed.fetch_add(1, Ordering::SeqCst);
                cv.notify_all();
            }
        })
    };
    let taker = {
        let (slot, taken) = (slot.clone(), taken.clone());
        std::thread::spawn(move || {
            while Instant::now() < deadline {
                let (m, cv) = &*slot;
                let mut g = loop {
                    match m.try_lock() {
                        Ok(g) => break g,
                        Err(_) => std::thread::yield_now(),
                    }
                };
                while *g == 0 {
                    let (next, _) = cv.wait_timeout(g, Duration::from_millis(50)).unwrap();
                    g = next;
                    if Instant::now() >= deadline {
                        return;
                    }
                }
                *g = 0;
                taken.fetch_add(1, Ordering::SeqCst);
                cv.notify_all();
            }
        })
    };

    let counted: u64 = workers.into_iter().map(|w| w.join().unwrap()).sum();
    giver.join().unwrap();
    taker.join().unwrap();
    let total = *lock.lock().unwrap();
    let violations = violations.load(Ordering::SeqCst);
    let (handed, taken) = (handed.load(Ordering::SeqCst), taken.load(Ordering::SeqCst));
    // SAFETY: a plain integer the stand-in only ever sets to 1.
    let fallback = unsafe { std::ptr::read_volatile(&raw const prro_vista_shim_fallback_used) };

    println!("seconds            {secs}");
    println!("threads            {THREADS}");
    println!(
        "stand-in fallback  {}",
        if fallback != 0 {
            "USED (this Windows has no TryAcquireSRWLockExclusive)"
        } else {
            "not used (Windows' own function)"
        }
    );
    println!("increments         {total} (counted by the threads: {counted})");
    println!(
        "try_lock           taken {} busy {}",
        try_ok.load(Ordering::Relaxed),
        try_busy.load(Ordering::Relaxed)
    );
    println!("two inside at once {violations}");
    println!("handed / taken     {handed} / {taken}");
    let ok = violations == 0 && total == counted && handed.abs_diff(taken) <= 1 && taken > 0;
    println!("{}", if ok { "RESULT: OK" } else { "RESULT: VIOLATION" });
    std::process::exit(if ok { 0 } else { 1 });
}
