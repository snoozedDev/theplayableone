//! Places for the title's small blocks of 2 MiB pages.
//!
//! The title asks `XMemVirtualAlloc(0, 4 KiB, MEM_RESERVE | MEM_COMMIT | 2 MiB
//! pages, 0x283, 0x2004)` for each depth texture it makes with memory of its
//! own, and was not seen to give such a block back in play. A host
//! reservation for each leaves a gap of almost 2 MiB after every block. Wine
//! keeps the gaps in a table of fixed size and aborts the process when it is
//! full, at about 131 000 blocks; long before that each request is slow,
//! there and on Windows.
//!
//! Here such a block takes the next place in a larger reservation (an
//! arena), still at a 2 MiB step, committed and write-watched as asked.
//! Arenas lie side by side, so they leave no gaps. A block the title gives
//! back (its `VirtualFree` comes through here) frees its place for the next.
//!
//! The approach and the measurements in play are FinSeifert's
//! (<https://github.com/skuza-oss/vodka/pull/3089>).
#![allow(non_snake_case)]
// Title code calls this through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_ADDRESS, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, GetLastError,
    SetLastError,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc,
    VirtualFree as HostVirtualFree,
};
use windows_sys::core::BOOL;

use super::xmem::{MEM_WRITE_WATCH, MIB, host_alloc};
use crate::{HleModule, hle_export};

/// The largest request that takes a place here.
pub(super) const MOST: usize = 64 << 10;
/// From one place to the next: the alignment the title asked for.
const STEP: usize = 2 * MIB;
/// One arena. Wine takes about 4 ms for each GiB of a write-watched
/// reservation, with the other threads' memory calls waiting, so a large one
/// would be a stall in play.
const ARENA: usize = 256 * MIB;
const PLACES: usize = ARENA / STEP;
/// The most blocks at a time under Wine. Each splits its arena's mapping
/// twice, and Linux by common default allows a process 1 048 576 mappings.
/// Wine aborts when it cannot get another, so the title's request fails
/// first, as it does when its address range is full, and the driver and the
/// rest of the process keep over 200 000.
const MOST_ON_WINE: u64 = 400_000;
/// How often the counts are logged while requests come.
const SAY_EVERY: Duration = Duration::from_secs(60);

/// What the title passed to `XMemVirtualAlloc`: type, flags and protection.
/// Blocks share an arena only with blocks asked for alike.
pub(super) type Asked = (u32, u64, u32);

struct Arena {
    asked: Asked,
    /// The places that hold a block, a bit each.
    live: [u64; PLACES.div_ceil(64)],
}

#[derive(Default)]
struct Class {
    /// The places of the newest arena not handed out yet: next and end.
    fresh: (usize, usize),
    /// Places given back.
    free: Vec<usize>,
    /// No further arena could be reserved. The title's range only fills up,
    /// so it is not tried again.
    full: bool,
}

struct Blocks {
    /// By address.
    arenas: BTreeMap<usize, Arena>,
    classes: BTreeMap<Asked, Class>,
    handed_out: u64,
    given_back: u64,
    /// [`MOST_ON_WINE`] was reached and said.
    limited: bool,
    /// Since the last line in the log: when it was, and the requests, their
    /// time and the longest.
    said: Option<Instant>,
    requests: u32,
    time: Duration,
    longest: Duration,
}

static BLOCKS: Mutex<Blocks> = Mutex::new(Blocks::new());
/// The lowest and highest address of any arena: most of the title's
/// `VirtualFree` calls pass without the lock.
static BOUNDS: [AtomicUsize; 2] = [AtomicUsize::new(usize::MAX), AtomicUsize::new(0)];
/// Small requests that failed.
static FAILED: AtomicU64 = AtomicU64::new(0);

fn blocks() -> MutexGuard<'static, Blocks> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Counts a request for a small block that failed: how many have now.
pub(super) fn failed() -> u64 {
    FAILED.fetch_add(1, Relaxed) + 1
}

/// A place for a block of `size` bytes, its pages committed with the host
/// protection `protect` if `commit`. `Ok(None)` when there is no place left
/// and no room for another arena; an error when the host cannot commit or
/// there are [`MOST_ON_WINE`].
pub(super) fn alloc(
    size: usize,
    commit: bool,
    protect: u32,
    asked: Asked,
) -> Result<Option<*mut c_void>, u32> {
    let started = Instant::now();
    let mut blocks = blocks();
    if blocks.handed_out - blocks.given_back >= MOST_ON_WINE && larp_gpu::on_wine() {
        if !std::mem::replace(&mut blocks.limited, true) {
            tracing::warn!("small title blocks: {MOST_ON_WINE} held, further requests fail");
        }
        return Err(ERROR_NOT_ENOUGH_MEMORY);
    }
    let Some(place) = blocks.place(asked, protect) else {
        return Ok(None);
    };
    if commit {
        // SAFETY: pages of a place of ours that holds no block.
        let done = unsafe { VirtualAlloc(place as *const c_void, size, MEM_COMMIT, protect) };
        if done.is_null() {
            // SAFETY: read this thread's error before anything else.
            let error = unsafe { GetLastError() };
            blocks.classes.entry(asked).or_default().free.push(place);
            return Err(error);
        }
    }
    let (arena, word, bit) = blocks.arena_of(place).expect("a place lies in an arena");
    arena.live[word] |= bit;
    blocks.handed_out += 1;
    blocks.count(started);
    Ok(Some(place as *mut c_void))
}

impl Blocks {
    const fn new() -> Self {
        Self {
            arenas: BTreeMap::new(),
            classes: BTreeMap::new(),
            handed_out: 0,
            given_back: 0,
            limited: false,
            said: None,
            requests: 0,
            time: Duration::ZERO,
            longest: Duration::ZERO,
        }
    }

    /// A place that holds no block, from a new arena if need be.
    fn place(&mut self, asked: Asked, protect: u32) -> Option<usize> {
        let class = self.classes.entry(asked).or_default();
        if let Some(place) = class.free.pop() {
            return Some(place);
        }
        if class.fresh.0 == class.fresh.1 {
            if class.full {
                return None;
            }
            let kind = MEM_RESERVE | MEM_WRITE_WATCH;
            let base = match host_alloc(std::ptr::null_mut(), ARENA, kind, protect, asked.1, STEP) {
                Ok(at) => at as usize,
                Err(error) => {
                    class.full = true;
                    tracing::warn!(
                        error,
                        arenas = self.arenas.len(),
                        "small title blocks: no room for another arena"
                    );
                    return None;
                }
            };
            class.fresh = (base, base + ARENA);
            // Told without the commit: not all of an arena is readable.
            larp_gpu::regions::reserved(
                base,
                ARENA,
                asked.0 & !MEM_COMMIT,
                asked.1,
                asked.2,
                false,
            );
            self.arenas.insert(
                base,
                Arena {
                    asked,
                    live: [0; PLACES.div_ceil(64)],
                },
            );
            BOUNDS[0].fetch_min(base, Relaxed);
            BOUNDS[1].fetch_max(base + ARENA, Relaxed);
        }
        let place = class.fresh.0;
        class.fresh.0 += STEP;
        Some(place)
    }

    /// The arena `address` lies in, and its place's bit there.
    fn arena_of(&mut self, address: usize) -> Option<(&mut Arena, usize, u64)> {
        let (&base, arena) = self.arenas.range_mut(..=address).next_back()?;
        let place = (address - base) / STEP;
        (place < PLACES).then_some((arena, place / 64, 1 << (place % 64)))
    }

    /// Counts a request begun at `started`, and logs the counts now and then.
    fn count(&mut self, started: Instant) {
        let took = started.elapsed();
        self.requests += 1;
        self.time += took;
        self.longest = self.longest.max(took);
        let since = self.said.get_or_insert(started).elapsed();
        if since < SAY_EVERY {
            return;
        }
        tracing::info!(
            handed_out = self.handed_out,
            given_back = self.given_back,
            arenas = self.arenas.len(),
            per_second = format_args!("{:.1}", f64::from(self.requests) / since.as_secs_f64()),
            average_us = format_args!(
                "{:.1}",
                self.time.as_secs_f64() * 1e6 / f64::from(self.requests)
            ),
            longest_us = self.longest.as_micros() as u64,
            "small title blocks"
        );
        self.said = Some(Instant::now());
        (self.requests, self.time, self.longest) = (0, Duration::ZERO, Duration::ZERO);
    }

    /// The title's `VirtualFree` of an address in an arena, answered as the
    /// host answers for a block with a reservation of its own. `None` for
    /// an address in no arena.
    fn free(&mut self, address: usize, size: usize, free_type: u32) -> Option<Result<(), u32>> {
        let (arena, word, bit) = self.arena_of(address)?;
        let (asked, live) = (arena.asked, arena.live[word] & bit != 0);
        let offset = address % STEP;
        let release = match free_type {
            MEM_RELEASE => true,
            MEM_DECOMMIT => false,
            _ => return Some(Err(ERROR_INVALID_PARAMETER)),
        };
        if release && size != 0 {
            return Some(Err(ERROR_INVALID_PARAMETER));
        }
        // Without a size the call means the whole block, named by its start.
        if !live || (size == 0 && offset != 0) || size > STEP - offset {
            return Some(Err(ERROR_INVALID_ADDRESS));
        }
        let len = if size == 0 { STEP } else { size };
        // SAFETY: pages of a block the title gives up, none of another's.
        if unsafe { HostVirtualFree(address as *mut c_void, len, MEM_DECOMMIT) } == 0 {
            // SAFETY: read this thread's error before anything else.
            return Some(Err(unsafe { GetLastError() }));
        }
        if release {
            arena.live[word] &= !bit;
            self.classes.entry(asked).or_default().free.push(address);
            self.given_back += 1;
        }
        Some(Ok(()))
    }
}

/// The title's `VirtualFree`: the host's, but for addresses in an arena. The
/// host would refuse to release most blocks there, and release the whole
/// arena for its first.
pub extern "system" fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> BOOL {
    let at = address as usize;
    if BOUNDS[0].load(Relaxed) <= at && at < BOUNDS[1].load(Relaxed) {
        let freed = blocks().free(at, size, free_type);
        match freed {
            Some(Ok(())) => return 1,
            Some(Err(error)) => {
                // SAFETY: the calling thread's error, as the host sets it.
                unsafe { SetLastError(error) };
                return 0;
            }
            None => {}
        }
    }
    // SAFETY: the title's own call, passed on unchanged.
    unsafe { HostVirtualFree(address, size, free_type) }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "smallblocks",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-memory-*"],
        exports: vec![hle_export!(VirtualFree)],
    }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery,
    };

    use super::*;
    use crate::modules::xmem::XMemVirtualAlloc;

    /// The title's request: kind and flags. Each test adds a bit of its own
    /// to the protection, so it has arenas no other test uses.
    const KIND: u32 = 0x2000_3000;
    const FLAGS: u64 = 0x283;

    fn take(protect: u32, size: usize) -> usize {
        let at = XMemVirtualAlloc(std::ptr::null_mut(), size, KIND, FLAGS, protect) as usize;
        assert_ne!(at, 0);
        assert_eq!(at % STEP, 0);
        assert!(at >= 1 << 32 && at + size <= 1 << 40);
        at
    }

    fn free(at: usize, size: usize, free_type: u32) -> Result<(), u32> {
        match VirtualFree(at as *mut c_void, size, free_type) {
            // SAFETY: this thread's error.
            0 => Err(unsafe { GetLastError() }),
            _ => Ok(()),
        }
    }

    fn query(at: usize) -> MEMORY_BASIC_INFORMATION {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `info` has room for the whole structure.
        let n = unsafe { VirtualQuery(at as *const c_void, &mut info, size_of_val(&info)) };
        assert_ne!(n, 0);
        info
    }

    /// The written pages of `[at, at + len)`, which are then watched anew.
    fn written(at: usize, len: usize) -> Vec<usize> {
        let mut pages = vec![0usize; len / 4096];
        let (mut n, mut granularity) = (pages.len(), 0);
        // SAFETY: `pages` holds `n` entries.
        let failed = unsafe {
            GetWriteWatch(
                1,
                at as *const c_void,
                len,
                pages.as_mut_ptr().cast(),
                &mut n,
                &mut granularity,
            )
        };
        assert_eq!(failed, 0, "not write-watched");
        pages.truncate(n);
        pages
    }

    fn write(at: usize, value: u8) {
        // SAFETY: a byte of a block committed read-write.
        unsafe { (at as *mut u8).write_volatile(value) }
    }

    fn read(at: usize) -> u8 {
        // SAFETY: a byte of a block committed read-write.
        unsafe { (at as *const u8).read_volatile() }
    }

    #[test]
    fn blocks_share_an_arena_and_fill_it_before_the_next() {
        let all: Vec<usize> = (0..PLACES + 1).map(|_| take(0x10_2004, 0x1000)).collect();
        let base = query(all[0]).AllocationBase as usize;
        assert_eq!(base, all[0]);
        for (i, &at) in all[..PLACES].iter().enumerate() {
            assert_eq!(at, base + i * STEP);
            assert_eq!(query(at).AllocationBase as usize, base);
        }
        assert_eq!(query(all[PLACES]).AllocationBase as usize, all[PLACES]);
        assert_ne!(all[PLACES], base);
    }

    #[test]
    fn a_block_is_committed_as_asked_and_no_further() {
        let at = take(0x20_2004, 0x2800);
        let info = query(at);
        assert_eq!(
            (info.State, info.Protect, info.RegionSize),
            (MEM_COMMIT, PAGE_READWRITE, 0x3000)
        );
        assert_eq!(query(at + 0x3000).State, MEM_RESERVE);
    }

    #[test]
    fn a_write_to_a_block_is_reported() {
        let (a, b) = (take(0x30_2004, 0x10000), take(0x30_2004, 0x10000));
        written(a, 0x10000);
        written(b, 0x10000);
        write(b + 0x5004, 1);
        assert_eq!(written(a, 0x10000), []);
        assert_eq!(written(b, 0x10000), [b + 0x5000]);
        assert_eq!(written(b, 0x10000), []);
    }

    #[test]
    fn a_released_block_s_place_is_used_again_and_cleared() {
        let (a, b) = (take(0x40_2004, 0x1000), take(0x40_2004, 0x1000));
        write(a, 7);
        write(b, 8);
        // The arena's first block: the host would release all of it.
        assert_eq!(free(a, 0, MEM_RELEASE), Ok(()));
        assert_eq!(query(a).State, MEM_RESERVE);
        assert_eq!(read(b), 8);
        assert_eq!(free(a, 0, MEM_RELEASE), Err(ERROR_INVALID_ADDRESS));
        assert_eq!(take(0x40_2004, 0x1000), a);
        assert_eq!(read(a), 0);
    }

    #[test]
    fn a_free_reaches_no_other_block() {
        let (a, b) = (take(0x50_2004, 0x2000), take(0x50_2004, 0x1000));
        write(b, 8);
        for (at, size, free_type, error) in [
            (a + 0x1000, 0, MEM_RELEASE, ERROR_INVALID_ADDRESS),
            (a, 0x1000, MEM_RELEASE, ERROR_INVALID_PARAMETER),
            (a, 0, MEM_RELEASE | MEM_DECOMMIT, ERROR_INVALID_PARAMETER),
            (a, STEP + 0x1000, MEM_DECOMMIT, ERROR_INVALID_ADDRESS),
            // A place not handed out.
            (b + STEP, 0, MEM_RELEASE, ERROR_INVALID_ADDRESS),
        ] {
            assert_eq!(
                free(at, size, free_type),
                Err(error),
                "{size:#x} {free_type:#x}"
            );
        }
        assert_eq!(query(a).State, MEM_COMMIT);
        assert_eq!(free(a + 0x1000, 0x1000, MEM_DECOMMIT), Ok(()));
        assert_eq!(query(a).RegionSize, 0x1000);
        assert_eq!(free(a, 0, MEM_DECOMMIT), Ok(()));
        assert_eq!(query(a).State, MEM_RESERVE);
        assert_eq!(read(b), 8);
        assert_eq!(free(a, 0, MEM_RELEASE), Ok(()));
    }

    #[test]
    fn other_requests_keep_reservations_of_their_own() {
        let null = std::ptr::null_mut();
        take(0x60_2004, 0x1000);
        for (size, kind, flags, protect) in [
            (MOST + 1, KIND, FLAGS, 0x60_2004),
            // 32-bit, write-combined, 64 KiB pages, host pages.
            (0x1000, KIND, FLAGS | 4, 0x60_2004),
            (0x1000, KIND, FLAGS, 0x60_2404),
            (0x1000, KIND | 0x40_0000, FLAGS, 0x60_2004),
            (0x1000, KIND & 0xffff, FLAGS, 0x60_2004),
        ] {
            let at = XMemVirtualAlloc(null, size, kind, flags, protect) as usize;
            assert_ne!(at, 0);
            assert!(
                blocks().arena_of(at).is_none(),
                "{size:#x} {kind:#x} {flags:#x} {protect:#x}"
            );
            assert_eq!(query(at).AllocationBase as usize, at);
            // The title's call goes on to the host.
            assert_eq!(free(at, 0, MEM_RELEASE), Ok(()));
        }
    }

    #[test]
    fn the_title_s_import_is_answered_here() {
        for dll in ["api-ms-win-core-memory-l1-1-0.dll", "KERNEL32.dll"] {
            let bound = crate::registry::lookup(dll, "VirtualFree");
            assert_eq!(bound, Some(VirtualFree as *const () as usize));
        }
    }

    /// The title's request until it fails: far past the count at which Wine
    /// aborts when each block has a reservation of its own.
    #[test]
    #[ignore = "fills the title's address range"]
    fn requests_fail_in_the_end_and_go_on_once_a_block_is_released() {
        let ask = || XMemVirtualAlloc(std::ptr::null_mut(), 0x1000, KIND, FLAGS, 0x2004) as usize;
        let (mut made, mut last, mut times) = (0, 0, Vec::new());
        loop {
            let started = Instant::now();
            let at = ask();
            times.push(started.elapsed());
            if at == 0 {
                break;
            }
            write(at, 1);
            (made, last) = (made + 1, at);
            if made % 50_000 == 0 {
                times.sort_unstable();
                let (median, longest) = (times[times.len() / 2], times[times.len() - 1]);
                println!("{made} blocks: median {median:?}, longest {longest:?}");
                times.clear();
            }
        }
        println!("failed after {made} blocks");
        assert!(made >= MOST_ON_WINE);
        assert_eq!(made == MOST_ON_WINE, larp_gpu::on_wine());
        let started = Instant::now();
        assert!((0..1000).all(|_| ask() == 0));
        println!("a request that fails: {:?}", started.elapsed() / 1000);
        assert_eq!(free(last, 0, MEM_RELEASE), Ok(()));
        assert_eq!(ask(), last);
        assert_eq!(ask(), 0);
        // The rest of the process can still map memory.
        // SAFETY: a new reservation at an address of the host's choice.
        let other = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                64 * MIB,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        assert!(!other.is_null());
    }
}
