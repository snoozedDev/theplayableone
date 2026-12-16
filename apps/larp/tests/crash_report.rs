//! A crash that damages our own heap must still be reported and must still
//! end the process. The report is written by the thread that faulted inside
//! the allocator, so it cannot allocate.
#![cfg(windows)]

use std::alloc::{Layout, alloc, dealloc};
use std::hint::black_box;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The allocator of the `vodka` program.
#[global_allocator]
static HEAP: mimalloc::MiMalloc = mimalloc::MiMalloc;

const CHILD: &str = "LARP_TEST_DAMAGED_HEAP_LOG";
const LIMIT: Duration = Duration::from_secs(30);

/// Writes to freed blocks, as a use after free does. The allocator keeps its
/// list of free blocks in them, so it follows this value and faults.
fn damage_the_heap_and_allocate() {
    const NO_ADDRESS: u64 = 0x8f5d_e634_0000_0034;
    for size in [16, 32, 48, 64, 80, 96, 112, 128] {
        let layout = Layout::from_size_align(size, 8).unwrap();
        // SAFETY: none. The writes after `dealloc` are the damage, in a
        // process started only for this.
        unsafe {
            let blocks: [*mut u8; 64] = std::array::from_fn(|_| alloc(layout));
            for block in blocks {
                dealloc(block, layout);
            }
            for block in blocks {
                block.cast::<u64>().write_volatile(NO_ADDRESS);
            }
        }
    }
    let layout = Layout::from_size_align(16, 8).unwrap();
    for _ in 0..100_000 {
        // SAFETY: the layout is not empty.
        black_box(unsafe { alloc(layout) });
    }
}

#[test]
fn a_crash_in_a_damaged_heap_is_reported_and_ends_the_process() {
    if let Some(log) = std::env::var_os(CHILD) {
        larp_loader::log_crashes_to(log.into());
        larp_loader::report_crashes();
        damage_the_heap_and_allocate();
        return;
    }
    let log = std::env::temp_dir().join(format!("larp-damaged-heap-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let program = std::env::current_exe().unwrap();
    let mut child = Command::new(&program)
        .args([
            "--exact",
            "a_crash_in_a_damaged_heap_is_reported_and_ends_the_process",
        ])
        .env(CHILD, &log)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break Some(status),
            None if started.elapsed() > LIMIT => {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let report = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);

    let module = program.file_name().unwrap().to_str().unwrap();
    let header = format!("larp: unhandled exception 0xc0000005 at {module}+0x");
    assert!(
        report.contains(&header),
        "ended with {status:?}, report: {report:?}"
    );
    assert!(report.contains(&format!("\n  #0  {module}+0x")), "{report}");
    assert!(report.contains("\n  #1  "), "{report}");
    let status = status.expect("the process went on after the crash");
    assert_eq!(status.code(), Some(0xc000_0005_u32 as i32));
}
