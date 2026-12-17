//! Port of the parts of `src/misc.h` the position needs.

use std::mem::MaybeUninit;

/// `prefetch(addr)`: asks for the cache line of `addr` in the closest cache,
/// as C++ does before it reads it. Changes no result; a no-op where the
/// instruction is not enabled at compile time.
#[inline(always)]
pub fn prefetch<T>(addr: *const T) {
    // SAFETY: a prefetch does not access memory, whatever the address.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse"))]
    unsafe {
        core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(addr.cast())
    };
    #[cfg(all(target_arch = "x86", target_feature = "sse"))]
    unsafe {
        core::arch::x86::_mm_prefetch::<{ core::arch::x86::_MM_HINT_T0 }>(addr.cast())
    };
    #[cfg(not(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "sse")))]
    let _ = addr;
}

/// xorshift64star pseudo-random number generator, as in C++ (`PRNG`). It
/// seeds the Zobrist keys and the magic search, so it must give the same
/// sequence: the magics only change the table layout, but the keys are output.
pub struct Prng {
    s: u64,
}

impl Prng {
    pub fn new(seed: u64) -> Prng {
        assert!(seed != 0);
        Prng { s: seed }
    }

    #[inline]
    pub fn rand(&mut self) -> u64 {
        self.s ^= self.s >> 12;
        self.s ^= self.s << 25;
        self.s ^= self.s >> 27;
        self.s.wrapping_mul(2685821657736338717)
    }

    /// Output values only have 1/8th of their bits set on average.
    #[inline]
    pub fn sparse_rand(&mut self) -> u64 {
        self.rand() & self.rand() & self.rand()
    }
}

/// A list of at most N values on the stack, `ValueList` in C++. As in C++, the
/// slots past the end are left uninitialized, so that making a list costs
/// nothing whatever N.
#[derive(Clone)]
pub struct ValueList<T: Copy, const N: usize> {
    values: [MaybeUninit<T>; N],
    size: usize,
}

impl<T: Copy, const N: usize> Default for ValueList<T, N> {
    #[inline(always)]
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy, const N: usize> ValueList<T, N> {
    #[inline(always)]
    pub fn new() -> Self {
        ValueList { values: [const { MaybeUninit::uninit() }; N], size: 0 }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.size
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    #[inline(always)]
    pub fn clear(&mut self) {
        self.size = 0;
    }

    /// Panics on overflow, where C++ only asserts.
    #[inline(always)]
    pub fn push(&mut self, v: T) {
        self.values[self.size] = MaybeUninit::new(v);
        self.size += 1;
    }

    /// Pushes the value only if it is below `max` (`push_back_if_lt`).
    #[inline(always)]
    pub fn push_if_lt(&mut self, v: T, max: T)
    where
        T: PartialOrd,
    {
        if v < max {
            self.push(v);
        }
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[T] {
        let values = &self.values[..self.size];
        // SAFETY: push initialized the first `size` slots, and MaybeUninit<T>
        // has the layout of T.
        unsafe { std::slice::from_raw_parts(values.as_ptr().cast(), values.len()) }
    }
}

// ---------------------------------------------------------------------------
// The counters of the search threads

/// `RelaxedAtomic<u64>` for a counter that one thread increments (its
/// owner) while the others read it: the `nodes` and `tbHits` of a worker.
/// As in C++, `++` is a relaxed load and a relaxed store, not a
/// read-modify-write, so with one thread it costs a plain increment.
///
/// On 64-bit targets it is an `AtomicU64`. On 32-bit targets a 64-bit
/// atomic store is a locked `cmpxchg8b` loop (i586) or an
/// `ldrexd`/`strexd` loop (ARMv7), and 32-bit PowerPC has none at all, so
/// the counter is two `AtomicU32` halves: the owner increments the low half
/// with a plain store, and only when it wraps (every 2^32 increments) does
/// it update the high half, inside a sequence lock that a reader retries
/// on, so that no reader ever sees a torn value (Boehm, "Can seqlocks get
/// along with programming language memory models?", 2012, the fence-based
/// form). The feature `counter32` selects that form on any target, to test
/// it natively.
#[cfg(not(any(feature = "counter32", target_pointer_width = "32")))]
pub struct RelaxedCounter(std::sync::atomic::AtomicU64);

#[cfg(not(any(feature = "counter32", target_pointer_width = "32")))]
impl RelaxedCounter {
    pub const fn new() -> Self {
        RelaxedCounter(std::sync::atomic::AtomicU64::new(0))
    }

    /// `++counter`, by the owner only.
    #[inline(always)]
    pub fn increment(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.0.store(self.0.load(Relaxed).wrapping_add(1), Relaxed);
    }

    /// The value, read by the owner.
    #[inline(always)]
    pub fn get_own(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The value, read by any thread.
    #[inline]
    pub fn get(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets the value while no thread increments it (between searches).
    pub fn set(&self, v: u64) {
        self.0.store(v, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(any(feature = "counter32", target_pointer_width = "32"))]
pub struct RelaxedCounter {
    lo: std::sync::atomic::AtomicU32,
    hi: std::sync::atomic::AtomicU32,
    /// Odd while the owner updates the two halves together
    seq: std::sync::atomic::AtomicU32,
}

#[cfg(any(feature = "counter32", target_pointer_width = "32"))]
impl RelaxedCounter {
    pub const fn new() -> Self {
        use std::sync::atomic::AtomicU32;
        RelaxedCounter { lo: AtomicU32::new(0), hi: AtomicU32::new(0), seq: AtomicU32::new(0) }
    }

    /// `++counter`, by the owner only.
    #[inline(always)]
    pub fn increment(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let lo = self.lo.load(Relaxed).wrapping_add(1);
        if lo != 0 {
            self.lo.store(lo, Relaxed);
        } else {
            self.carry();
        }
    }

    /// The low half wraps: both halves change, inside the sequence lock.
    #[cold]
    #[inline(never)]
    fn carry(&self) {
        use std::sync::atomic::{fence, Ordering::*};
        let s = self.seq.load(Relaxed);
        self.seq.store(s.wrapping_add(1), Relaxed);
        fence(Release);
        self.hi.store(self.hi.load(Relaxed).wrapping_add(1), Relaxed);
        self.lo.store(0, Relaxed);
        self.seq.store(s.wrapping_add(2), Release);
    }

    /// The value, read by the owner: no other thread writes it.
    #[inline(always)]
    pub fn get_own(&self) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        ((self.hi.load(Relaxed) as u64) << 32) | self.lo.load(Relaxed) as u64
    }

    /// The value, read by any thread: retried while the owner carries into
    /// the high half, so never torn.
    #[inline]
    pub fn get(&self) -> u64 {
        use std::sync::atomic::{fence, Ordering::*};
        loop {
            let s1 = self.seq.load(Acquire);
            let hi = self.hi.load(Relaxed);
            let lo = self.lo.load(Relaxed);
            fence(Acquire);
            let s2 = self.seq.load(Relaxed);
            if s1 == s2 && s1 & 1 == 0 {
                return ((hi as u64) << 32) | lo as u64;
            }
            std::hint::spin_loop();
        }
    }

    /// Sets the value while no thread increments it (between searches),
    /// inside the sequence lock, so that a reader never sees it torn.
    pub fn set(&self, v: u64) {
        use std::sync::atomic::{fence, Ordering::*};
        let s = self.seq.load(Relaxed);
        self.seq.store(s.wrapping_add(1), Relaxed);
        fence(Release);
        self.hi.store((v >> 32) as u32, Relaxed);
        self.lo.store(v as u32, Relaxed);
        self.seq.store(s.wrapping_add(2), Release);
    }
}

impl Default for RelaxedCounter {
    fn default() -> Self {
        Self::new()
    }
}

/// `bestMoveChanges` of a worker: incremented by its owner, read and reset
/// by the main thread at the end of its iterations, racing with the owner as
/// in C++ (a reset can be lost, an increment can be lost). Two writers, so
/// no sequence lock: on 32-bit targets a plain `AtomicU32`. It cannot wrap
/// there: it grows by at most one per root move searched, at most 218 per
/// search of the root, a few tens of searches per iteration (the aspiration
/// window doubles at each), 245 iterations: below 2^32.
#[cfg(not(any(feature = "counter32", target_pointer_width = "32")))]
pub type BestMoveChanges = std::sync::atomic::AtomicU64;
#[cfg(any(feature = "counter32", target_pointer_width = "32"))]
pub type BestMoveChanges = std::sync::atomic::AtomicU32;

/// `engine_version_info()`: `Stockfish dev-YYYYMMDD-<sha8>` as the C++
/// Makefile builds it from git (`-m` after the date when the tree differs
/// from the commit, `nogit` without git; build.rs), followed by
/// ` (Rust port)` so that a GUI tells the two engines apart.
pub fn engine_version_info() -> String {
    let modified = if env!("SF_GIT_DIFFINDEX").is_empty() { "" } else { "-m" };
    format!("Stockfish dev-{}{modified}-{} (Rust port)", env!("SF_GIT_DATE"), env!("SF_GIT_SHA"))
}

/// `engine_info()`: the start-up line, or with `to_uci` the `id` lines.
pub fn engine_info(to_uci: bool) -> String {
    format!(
        "{}{}the Stockfish developers (see AUTHORS file)",
        engine_version_info(),
        if to_uci { "\nid author " } else { " by " }
    )
}

/// `compiler_info()`, in the shape of C++ for the Rust compiler: the
/// compiler and the system, the target triple for the architecture, the
/// word size and the instruction set extensions the build may use (those of
/// C++'s list that the target enables), and the full version of the
/// compiler where C++ prints `__VERSION__`. The labels are those of C++.
pub fn compiler_info() -> String {
    let os = if cfg!(target_os = "macos") || cfg!(target_os = "ios") {
        "Apple"
    } else if cfg!(target_os = "android") {
        "Android"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else if cfg!(all(windows, target_pointer_width = "64")) {
        "Microsoft Windows 64-bit"
    } else if cfg!(windows) {
        "Microsoft Windows 32-bit"
    } else {
        "unknown system"
    };
    // "rustc 1.85.1 (4eb161250 2025-03-15)": the version is the second word
    let full = env!("SF_RUSTC_VERSION");
    let version = full.split_whitespace().nth(1).unwrap_or("(unknown version)");

    let mut settings = String::from(if cfg!(target_pointer_width = "64") { "64bit" } else { "32bit" });
    for (enabled, name) in [
        (cfg!(target_feature = "avx512f"), " AVX512"),
        (cfg!(target_feature = "bmi2"), " BMI2"),
        (cfg!(target_feature = "avx2"), " AVX2"),
        (cfg!(target_feature = "sse4.1"), " SSE41"),
        (cfg!(target_feature = "ssse3"), " SSSE3"),
        (cfg!(target_feature = "sse2"), " SSE2"),
        (cfg!(target_feature = "neon"), " NEON"),
        (cfg!(target_feature = "popcnt"), " POPCNT"),
        (cfg!(debug_assertions), " DEBUG"),
    ] {
        if enabled {
            settings += name;
        }
    }

    format!(
        "\nCompiled by                : rustc {version} on {os}\
         \nCompilation architecture   : {}\
         \nCompilation settings       : {settings}\
         \nCompiler __VERSION__ macro : {full}\n",
        env!("SF_TARGET")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_counts_across_the_32_bit_boundary() {
        let c = RelaxedCounter::new();
        c.set((1 << 32) - 3);
        for i in 0..6u64 {
            assert_eq!(c.get(), (1 << 32) - 3 + i);
            assert_eq!(c.get_own(), c.get());
            c.increment();
        }
        c.set(u64::MAX);
        c.increment();
        assert_eq!(c.get(), 0);
    }

    #[test]
    fn counter_is_never_torn() {
        // One writer crossing 32-bit boundaries, readers that must only see
        // values that increase and that lie in the ranges written
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        use std::sync::Arc;
        const HALF: u64 = 500_000;
        let c = Arc::new(RelaxedCounter::new());
        let done = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicUsize::new(0));
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let (c, done, started) = (c.clone(), done.clone(), started.clone());
                std::thread::spawn(move || {
                    let mut last = 0;
                    let mut reads = 0u64;
                    started.fetch_add(1, Relaxed);
                    while !done.load(Relaxed) {
                        let v = c.get();
                        let near = (v + HALF) >> 32 << 32;
                        assert!(v >= last, "decreasing: {v:#x} after {last:#x}");
                        assert!(v == 0 || (v + HALF >= near && v <= near + HALF), "torn: {v:#x}");
                        last = v;
                        reads += 1;
                    }
                    reads
                })
            })
            .collect();
        // the readers read while the writer writes
        while started.load(Relaxed) < 2 {
            std::thread::yield_now();
        }
        for k in 1..=4u64 {
            c.set((k << 32) - HALF);
            for _ in 0..2 * HALF {
                c.increment();
            }
            assert_eq!(c.get(), (k << 32) + HALF);
        }
        done.store(true, Relaxed);
        for r in readers {
            r.join().unwrap();
        }
    }
}
