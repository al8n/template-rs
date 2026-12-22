//! Deterministic instruction-count and zero-noise allocation benchmark driver.
//!
//! Intended for `ci/bench/icount_run.py` under Valgrind Callgrind (two-point `k1`/`k2` iteration
//! differencing) and for exact, zero-noise allocation counting via a forwarding global allocator.
//!
//! Usage:
//! - `icount --list`                        list case names, one per line
//! - `icount --check` | `--test`            verify deterministic checksums for every case
//! - `icount --alloc --check`               verify deterministic allocation invariants
//! - `icount --alloc [--only <case>|<case>]` emit JSON allocation counts (`alloc_count`,
//!   `alloc_bytes`, `peak_bytes`)
//! - `icount <case> <iters>`                run `<case>` for `<iters>` iterations after warmup
//! - `icount --only <case> --iterations <n>` equivalent long-flag form

use std::{
  alloc::{GlobalAlloc, Layout, System},
  cell::Cell,
  env,
  hint::black_box,
  process,
  sync::atomic::{AtomicBool, Ordering},
};

/// Warmup iterations run before the counted loop so allocator bins and caches reach steady state
/// prior to iteration 1, keeping `k1` and `k2` totals strictly linear.
const WARMUP_ITERS: usize = 8;

/// Inner loop repetitions for the zero-alloc version scan so each iteration has ample instruction
/// signal under Callgrind.
const VERSION_SCAN_REPS: usize = 256;

/// Gate that disables thread-local bookkeeping outside `--alloc` measurement windows so Callgrind
/// runs pay only a single relaxed atomic load on allocations and never touch TLS.
static COUNTING_ACTIVE: AtomicBool = AtomicBool::new(false);

thread_local! {
  static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
  static ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
  static LIVE_BYTES: Cell<usize> = const { Cell::new(0) };
  static PEAK_BYTES: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

// SAFETY: Every method forwards directly to `std::alloc::System` with identical arguments,
// upholding `GlobalAlloc`'s contract exactly as `System` does. Bookkeeping runs only while
// `COUNTING_ACTIVE` is true and accesses pre-initialized `Cell` thread-locals via `try_with`,
// never allocating or re-entering the global allocator.
unsafe impl GlobalAlloc for CountingAllocator {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    // SAFETY: Caller upholds `GlobalAlloc::alloc`'s contract, forwarded verbatim to `System`.
    let ptr = unsafe { System.alloc(layout) };
    if !ptr.is_null() && COUNTING_ACTIVE.load(Ordering::Relaxed) {
      record_alloc(layout.size());
    }
    ptr
  }

  unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
    // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed`'s contract, forwarded verbatim to `System`.
    let ptr = unsafe { System.alloc_zeroed(layout) };
    if !ptr.is_null() && COUNTING_ACTIVE.load(Ordering::Relaxed) {
      record_alloc(layout.size());
    }
    ptr
  }

  unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    // SAFETY: Caller upholds `GlobalAlloc::realloc`'s contract (`ptr` originated from `System`
    // with `layout`), forwarded verbatim to `System`.
    let out = unsafe { System.realloc(ptr, layout, new_size) };
    if !out.is_null() && COUNTING_ACTIVE.load(Ordering::Relaxed) {
      record_realloc(layout.size(), new_size);
    }
    out
  }

  unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
    if COUNTING_ACTIVE.load(Ordering::Relaxed) {
      record_dealloc(layout.size());
    }
    // SAFETY: Caller upholds `GlobalAlloc::dealloc`'s contract (`ptr` originated from `System`
    // with `layout`), forwarded verbatim to `System`.
    unsafe { System.dealloc(ptr, layout) }
  }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn record_alloc(size: usize) {
  let _ = ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
  let _ = ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(size)));
  let _ = LIVE_BYTES.try_with(|live| {
    let now = live.get().saturating_add(size);
    live.set(now);
    let _ = PEAK_BYTES.try_with(|peak| {
      if now > peak.get() {
        peak.set(now);
      }
    });
  });
}

fn record_realloc(old_size: usize, new_size: usize) {
  let _ = ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
  let _ = ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(new_size)));
  let _ = LIVE_BYTES.try_with(|live| {
    let now = if new_size >= old_size {
      live.get().saturating_add(new_size - old_size)
    } else {
      live.get().saturating_sub(old_size - new_size)
    };
    live.set(now);
    let _ = PEAK_BYTES.try_with(|peak| {
      if now > peak.get() {
        peak.set(now);
      }
    });
  });
}

fn record_dealloc(size: usize) {
  let _ = LIVE_BYTES.try_with(|live| live.set(live.get().saturating_sub(size)));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AllocStats {
  alloc_count: usize,
  alloc_bytes: usize,
  peak_bytes: usize,
}

struct CountingGuard;

impl Drop for CountingGuard {
  fn drop(&mut self) {
    COUNTING_ACTIVE.store(false, Ordering::Relaxed);
  }
}

/// Measures allocations made by a single execution of `body` on the current thread.
fn measure_alloc(body: impl FnOnce() -> u64) -> (u64, AllocStats) {
  ALLOC_COUNT.with(|c| c.set(0));
  ALLOC_BYTES.with(|b| b.set(0));
  LIVE_BYTES.with(|l| l.set(0));
  PEAK_BYTES.with(|p| p.set(0));

  COUNTING_ACTIVE.store(true, Ordering::Relaxed);
  let guard = CountingGuard;
  let checksum = black_box(body());
  drop(guard);

  let stats = AllocStats {
    alloc_count: ALLOC_COUNT.with(Cell::get),
    alloc_bytes: ALLOC_BYTES.with(Cell::get),
    peak_bytes: PEAK_BYTES.with(Cell::get),
  };
  (checksum, stats)
}

#[inline]
fn fnv1a_fold(mut hash: u64, bytes: &[u8]) -> u64 {
  for &byte in bytes {
    hash ^= u64::from(byte);
    hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
  }
  hash
}

#[inline(never)]
fn case_version_scan() -> u64 {
  let bytes = black_box(template_rs::VERSION.as_bytes());
  let mut hash = 0xCBF2_9CE4_8422_2325u64;
  for _ in 0..VERSION_SCAN_REPS {
    hash = fnv1a_fold(hash, black_box(bytes));
  }
  black_box(hash)
}

#[cfg(any(feature = "std", feature = "alloc"))]
#[inline(never)]
fn case_name_alloc() -> u64 {
  let owned = black_box(template_rs::name());
  let hash = fnv1a_fold(0xCBF2_9CE4_8422_2325u64, black_box(owned.as_bytes()));
  drop(owned);
  black_box(hash)
}

#[cfg(not(any(feature = "std", feature = "alloc")))]
#[inline(never)]
fn case_name_alloc() -> u64 {
  let owned = black_box(String::from(template_rs::VERSION));
  let hash = fnv1a_fold(0xCBF2_9CE4_8422_2325u64, black_box(owned.as_bytes()));
  drop(owned);
  black_box(hash)
}

struct Case {
  name: &'static str,
  expect_zero_alloc: bool,
  run: fn() -> u64,
}

const CASES: &[Case] = &[
  Case {
    name: "version_scan",
    expect_zero_alloc: true,
    run: case_version_scan,
  },
  Case {
    name: "name_alloc",
    expect_zero_alloc: false,
    run: case_name_alloc,
  },
];

fn find_case(name: &str) -> &'static Case {
  CASES.iter().find(|c| c.name == name).unwrap_or_else(|| {
    eprintln!("unknown icount case: `{name}`");
    process::exit(2);
  })
}

fn check_cases() {
  for case in CASES {
    let a = (case.run)();
    let b = (case.run)();
    if a != b || a == 0 {
      eprintln!(
        "icount check failed for `{}`: first={a:#018x}, second={b:#018x}",
        case.name
      );
      process::exit(1);
    }
  }
  println!("icount check ok ({} cases)", CASES.len());
}

fn check_alloc_cases() {
  // Prime thread-local storage once before measuring any case.
  let _ = measure_alloc(|| 0);

  for case in CASES {
    // Warm up one-time fixtures (e.g. OnceLock/LazyLock) and allocator caches before counting.
    for _ in 0..WARMUP_ITERS {
      black_box((case.run)());
    }
    let (sum1, stats1) = measure_alloc(case.run);
    let (sum2, stats2) = measure_alloc(case.run);
    if sum1 != sum2 || sum1 == 0 {
      eprintln!(
        "icount alloc check failed for `{}`: checksum mismatch ({sum1:#018x} vs {sum2:#018x})",
        case.name
      );
      process::exit(1);
    }
    if stats1 != stats2 {
      eprintln!(
        "icount alloc check failed for `{}`: non-deterministic allocations ({stats1:?} vs {stats2:?})",
        case.name
      );
      process::exit(1);
    }
    if stats1.peak_bytes > stats1.alloc_bytes {
      eprintln!(
        "icount alloc check failed for `{}`: peak_bytes ({}) > alloc_bytes ({})",
        case.name, stats1.peak_bytes, stats1.alloc_bytes
      );
      process::exit(1);
    }
    if case.expect_zero_alloc
      && (stats1.alloc_count != 0 || stats1.alloc_bytes != 0 || stats1.peak_bytes != 0)
    {
      eprintln!(
        "icount alloc check failed for `{}`: expected 0 allocations, got {stats1:?}",
        case.name
      );
      process::exit(1);
    }
    if !case.expect_zero_alloc && stats1.alloc_count == 0 {
      eprintln!(
        "icount alloc check failed for `{}`: expected heap allocation, got 0",
        case.name
      );
      process::exit(1);
    }
  }
  println!("icount alloc check ok ({} cases)", CASES.len());
}

fn emit_alloc_json(selected: Option<&str>) {
  // Prime thread-local storage once before measuring any case.
  let _ = measure_alloc(|| 0);

  let targets: Vec<&'static Case> = match selected {
    Some(name) => vec![find_case(name)],
    None => CASES.iter().collect(),
  };

  println!("{{");
  println!("  \"cases\": {{");
  for (idx, case) in targets.iter().enumerate() {
    for _ in 0..WARMUP_ITERS {
      black_box((case.run)());
    }
    let (_, stats) = measure_alloc(case.run);
    let comma = if idx + 1 < targets.len() { "," } else { "" };
    println!(
      "    \"{}\": {{\"alloc_count\": {}, \"alloc_bytes\": {}, \"peak_bytes\": {}}}{comma}",
      case.name, stats.alloc_count, stats.alloc_bytes, stats.peak_bytes
    );
  }
  println!("  }}");
  println!("}}");
}

fn run_counted(name: &str, iters: usize) {
  let case = find_case(name);
  for _ in 0..WARMUP_ITERS {
    black_box((case.run)());
  }
  let mut checksum = 0u64;
  for _ in 0..iters {
    checksum = checksum.wrapping_add(black_box((case.run)()));
  }
  black_box(checksum);
  // Fixed-width formatting keeps stdout length identical across k1 and k2 runs.
  println!("{name} {iters:08} {checksum:016x}");
}

fn usage() -> ! {
  eprintln!(
    "usage: icount --list | --check | --alloc [--check | <case>] | <case> <iters> | --only <case> --iterations <iters>"
  );
  process::exit(2);
}

fn main() {
  let args: Vec<String> = env::args().skip(1).collect();
  if args.is_empty() {
    check_cases();
    return;
  }

  let mut list = false;
  let mut check = false;
  let mut alloc = false;
  let mut only: Option<String> = None;
  let mut iterations: Option<usize> = None;
  let mut positional: Vec<String> = Vec::new();

  let mut idx = 0;
  while idx < args.len() {
    match args[idx].as_str() {
      "--list" => {
        list = true;
        idx += 1;
      }
      "--check" | "--test" => {
        check = true;
        idx += 1;
      }
      "--alloc" => {
        alloc = true;
        idx += 1;
      }
      "--only" => {
        idx += 1;
        if idx >= args.len() {
          usage();
        }
        only = Some(args[idx].clone());
        idx += 1;
      }
      "--iterations" => {
        idx += 1;
        if idx >= args.len() {
          usage();
        }
        iterations = Some(args[idx].parse::<usize>().unwrap_or_else(|_| usage()));
        idx += 1;
      }
      "--bench" => {
        // Cargo passes `--bench` when invoking bench targets without `--`.
        idx += 1;
      }
      flag if flag.starts_with('-') => usage(),
      value => {
        positional.push(value.to_owned());
        idx += 1;
      }
    }
  }

  if list {
    if check || alloc || only.is_some() || iterations.is_some() || !positional.is_empty() {
      usage();
    }
    for case in CASES {
      println!("{}", case.name);
    }
    return;
  }

  if alloc {
    if iterations.is_some() {
      usage();
    }
    if check {
      if only.is_some() || !positional.is_empty() {
        usage();
      }
      check_alloc_cases();
      return;
    }
    let selected = match (only.as_deref(), positional.as_slice()) {
      (Some(name), []) => Some(name),
      (None, [name]) => Some(name.as_str()),
      (None, []) => None,
      _ => usage(),
    };
    emit_alloc_json(selected);
    return;
  }

  if check {
    if only.is_some() || iterations.is_some() || !positional.is_empty() {
      usage();
    }
    check_cases();
    return;
  }

  if only.is_none() && iterations.is_none() && positional.is_empty() {
    // Invoked with `--bench` alone.
    check_cases();
    return;
  }

  let (case_name, iters) = match (only, iterations, positional.as_slice()) {
    (Some(name), Some(n), []) => (name, n),
    (None, None, [name, n_str]) => {
      let n = n_str.parse::<usize>().unwrap_or_else(|_| usage());
      (name.clone(), n)
    }
    _ => usage(),
  };

  if iters == 0 {
    eprintln!("iterations must be positive");
    process::exit(2);
  }

  run_counted(&case_name, iters);
}
