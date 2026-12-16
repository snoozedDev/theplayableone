//! Says what is wrong with a pointer no process can have.
//!
//! An access at a non-canonical address faults with "read
//! 0xffffffffffffffff": the system does not pass the address on, and the
//! registers alone leave open where the value came from. A pointer with its
//! low bits right and something in its top bits was damaged, by a stray
//! write or by the memory itself. What tells these apart is in memory while
//! the report is written: whether the word the pointer was loaded from is
//! damaged too, and whether its neighbours are.
//!
//! Which word that was is not known here. The report shows where the damaged
//! value and the undamaged address are near the registers, and either can be
//! another word: the damaged value a copy of the register saved on the
//! stack, the undamaged address another reference to the same object. The
//! code at the fault says which place it loaded from.
//!
//! Nothing here allocates: the faulting thread may hold the allocator lock.
//! Each `fixed!` buffer holds the longest line it can be given.

use crate::crash::{Text, committed_at, diagnostic_bytes, fixed};
use std::fmt::Write as _;
use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD};

/// The address bits a process has: bit 47 and those above it are 0.
const USER: u64 = (1 << 47) - 1;
/// Below this nothing is ever mapped: a small number is not a pointer.
const LOWEST: u64 = 0x1_0000;
/// How far from a register's address the pointer's place is looked for.
const REACH: usize = 0x200;
/// The words shown before and from the place it was found at.
const BEFORE: usize = 2;
const SHOWN: usize = 8;

/// The registers in the order they are searched: the stack last, where a
/// copy says less than the object the pointer is in.
fn registers(c: &CONTEXT) -> [(&'static str, u64); 16] {
    [
        ("rax", c.Rax),
        ("rbx", c.Rbx),
        ("rcx", c.Rcx),
        ("rdx", c.Rdx),
        ("rsi", c.Rsi),
        ("rdi", c.Rdi),
        ("r8", c.R8),
        ("r9", c.R9),
        ("r10", c.R10),
        ("r11", c.R11),
        ("r12", c.R12),
        ("r13", c.R13),
        ("r14", c.R14),
        ("r15", c.R15),
        ("rbp", c.Rbp),
        ("rsp", c.Rsp),
    ]
}

/// The address `value` was before its top bits changed, if it is
/// non-canonical and memory is committed at its low 47 bits.
fn repaired(value: u64) -> Option<(u64, Text<900>)> {
    let low = value & USER;
    // All ones above: an address of the system's half, canonical.
    if value == low || value >> 47 == u64::MAX >> 47 || low < LOWEST {
        return None;
    }
    let protect = committed_at(low as usize)?;
    Some((low, protect))
}

fn word(at: usize) -> Option<u64> {
    diagnostic_bytes(at).map(u64::from_le_bytes)
}

/// The first place the registers point to, or up to `REACH` bytes past it,
/// that holds `value`. Not always the word a register was loaded from: see
/// the top of this file.
fn find(registers: &[(&'static str, u64)], value: u64) -> Option<(&'static str, usize, usize)> {
    registers
        .iter()
        .filter(|(_, base)| (LOWEST..=USER).contains(base))
        .find_map(|&(name, base)| {
            let base = base as usize;
            (0..REACH)
                .step_by(size_of::<u64>())
                .map_while(|offset| Some((offset, word(base.checked_add(offset)?)?)))
                .find(|&(_, found)| found == value)
                .map(|(offset, _)| (name, base, offset))
        })
}

/// After an access at an address no process can have, a few lines for each
/// register that holds a damaged pointer. Nothing for a non-canonical value
/// that is no address in its low bits either: that register holds something
/// else.
pub(crate) fn describe(record: &EXCEPTION_RECORD, context: &CONTEXT, mut line: impl FnMut(&str)) {
    if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION
        || record.ExceptionInformation[1] != usize::MAX
    {
        return;
    }
    let registers = registers(context);
    for &(name, value) in &registers {
        let Some((low, protect)) = repaired(value) else {
            continue;
        };
        let top = value ^ low;
        let set = if top.is_power_of_two() {
            fixed!(32, "bit {}", top.trailing_zeros())
        } else {
            fixed!(32, "the bits {top:#x}")
        };
        line(
            fixed!(
                1024,
                "  {name} is the address {low:#x} ({protect}) with {set} set"
            )
            .as_str(),
        );
        // Both, always: a saved copy of the damaged value must not hide that
        // the word it was loaded from is right.
        let places = [
            (find(&registers, value), "holds the same damaged value"),
            (find(&registers, low), "holds the undamaged address now"),
        ];
        if places.iter().all(|(found, _)| found.is_none()) {
            line(
                fixed!(
                    128,
                    "    neither value is within {REACH:#x} bytes of an address in a register now"
                )
                .as_str(),
            );
        }
        for (found, says) in places {
            let Some((from, base, offset)) = found else {
                continue;
            };
            let at = base + offset;
            line(fixed!(128, "    memory at {from}+{offset:#x} ({at:#x}) {says}").as_str());
            let first = at.saturating_sub(BEFORE * size_of::<u64>());
            // A word takes 19 bytes at most: a space, "0x" and 16 digits.
            let mut words = Text::<{ SHOWN * 19 }>::new();
            for i in 0..SHOWN {
                let _ = match word(first + i * size_of::<u64>()) {
                    Some(word) => write!(words, " {word:#x}"),
                    None => words.write_str(" unreadable"),
                };
            }
            line(fixed!(256, "    the words from {first:#x}:{words}").as_str());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::ptr::null;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_POINTERS, RemoveVectoredExceptionHandler,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc, VirtualFree,
    };

    /// An object, and a record with a pointer to it in its second word.
    struct Scene {
        object: Box<[u64; 16]>,
        record: Box<[u64; 80]>,
    }

    impl Scene {
        fn new() -> Self {
            let object = Box::new([7; 16]);
            let mut record = Box::new([0; 80]);
            record[0] = 0x1111;
            record[1] = object.as_ptr() as u64;
            record[2] = 0x2222;
            Self { object, record }
        }

        fn at(&self) -> u64 {
            self.object.as_ptr() as u64
        }

        fn context(&self, rax: u64) -> CONTEXT {
            // SAFETY: a zeroed CONTEXT is valid.
            let mut context: CONTEXT = unsafe { std::mem::zeroed() };
            context.Rax = rax;
            context.Rsi = self.record.as_ptr() as u64;
            // what the registers held in the crash this was written for:
            // small numbers, and data that is no pointer
            context.Rdi = 0xb3d;
            context.R10 = 0x8f5d_e634_0000_0034;
            context
        }
    }

    fn lines(context: &CONTEXT, address: usize) -> Vec<String> {
        // SAFETY: a zeroed EXCEPTION_RECORD is valid.
        let mut record: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        record.ExceptionCode = EXCEPTION_ACCESS_VIOLATION;
        record.ExceptionInformation[1] = address;
        let mut lines = Vec::new();
        describe(&record, context, |l| lines.push(l.to_owned()));
        lines
    }

    #[test]
    fn a_damaged_word_in_memory_is_found_with_its_neighbours() {
        for (top, said) in [
            (1 << 51, "bit 51"),
            (1 << 63, "bit 63"),
            (0x42a0 << 48, "the bits 0x42a0000000000000"),
        ] {
            let mut scene = Scene::new();
            let bad = scene.at() | top;
            scene.record[1] = bad;
            let lines = lines(&scene.context(bad), usize::MAX);
            let record = scene.record.as_ptr() as usize;
            assert_eq!(lines.len(), 3, "{lines:?}");
            assert_eq!(
                lines[0],
                format!(
                    "  rax is the address {:#x} (read-write) with {said} set",
                    scene.at()
                )
            );
            assert_eq!(
                lines[1],
                format!(
                    "    memory at rsi+0x8 ({:#x}) holds the same damaged value",
                    record + 8
                )
            );
            assert!(
                lines[2].contains(&format!(" 0x1111 {bad:#x} 0x2222 ")),
                "{}",
                lines[2]
            );
        }
    }

    #[test]
    fn a_word_that_is_right_in_memory_is_told_apart() {
        let scene = Scene::new();
        let lines = lines(&scene.context(scene.at() | 1 << 51), usize::MAX);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[1].starts_with("    memory at rsi+0x8 ("),
            "{}",
            lines[1]
        );
        assert!(
            lines[1].ends_with(") holds the undamaged address now"),
            "{}",
            lines[1]
        );
    }

    /// The damaged value saved on the stack says nothing about the word it
    /// was loaded from, which is right here.
    #[test]
    fn a_damaged_copy_does_not_hide_a_word_that_is_right() {
        let scene = Scene::new();
        let bad = scene.at() | 1 << 51;
        let mut stack = Box::new([0u64; 80]);
        stack[3] = 0x3333;
        stack[4] = bad;
        stack[5] = 0x4444;
        let mut context = scene.context(bad);
        context.Rsp = stack.as_ptr() as u64;
        let lines = lines(&context, usize::MAX);
        assert_eq!(lines.len(), 5, "{lines:?}");
        assert_eq!(
            lines[1],
            format!(
                "    memory at rsp+0x20 ({:#x}) holds the same damaged value",
                stack.as_ptr() as usize + 0x20
            )
        );
        assert!(
            lines[2].contains(&format!(" 0x3333 {bad:#x} 0x4444 ")),
            "{}",
            lines[2]
        );
        assert_eq!(
            lines[3],
            format!(
                "    memory at rsi+0x8 ({:#x}) holds the undamaged address now",
                scene.record.as_ptr() as usize + 8
            )
        );
        assert!(
            lines[4].contains(&format!(" 0x1111 {:#x} 0x2222 ", scene.at())),
            "{}",
            lines[4]
        );
    }

    #[test]
    fn a_pointer_from_elsewhere_is_still_named() {
        let mut scene = Scene::new();
        scene.record[1] = 0;
        let lines = lines(&scene.context(scene.at() | 1 << 51), usize::MAX);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[1].starts_with("    neither value is within 0x200 bytes"),
            "{}",
            lines[1]
        );
    }

    /// The longest bits and words there can be are printed whole.
    #[test]
    fn the_widest_values_are_not_cut_short() {
        let mut scene = Scene::new();
        let top = 0xffff_0000_0000_0000;
        let bad = scene.at() | top;
        scene.record.fill(u64::MAX);
        scene.record[2] = bad;
        let lines = lines(&scene.context(bad), usize::MAX);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[0].ends_with(&format!(" with the bits {top:#x} set")),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].ends_with(" holds the same damaged value"),
            "{}",
            lines[1]
        );
        let wide = " 0xffffffffffffffff";
        assert!(
            lines[2].ends_with(&format!(
                ":{} {bad:#x}{}",
                wide.repeat(BEFORE),
                wide.repeat(SHOWN - BEFORE - 1)
            )),
            "{}",
            lines[2]
        );
    }

    #[test]
    fn other_faults_and_other_values_add_nothing() {
        let scene = Scene::new();
        let bad = scene.at() | 1 << 51;
        assert!(lines(&scene.context(bad), 0x38).is_empty());
        // SAFETY: address space of its own, never committed; freed below.
        let reserved = unsafe { VirtualAlloc(null(), 0x1000, MEM_RESERVE, PAGE_NOACCESS) };
        assert!(!reserved.is_null());
        // canonical, of the system's half, a small number, and nothing there
        let empty = reserved as u64 | 1 << 51;
        for value in [scene.at(), u64::MAX, u64::MAX << 47, 1 << 51 | 0x50, empty] {
            let lines = lines(&scene.context(value), usize::MAX);
            assert!(lines.is_empty(), "{value:#x}: {lines:?}");
        }
        // SAFETY: the reservation made above.
        unsafe { VirtualFree(reserved, 0, MEM_RELEASE) };
    }

    thread_local! {
        static CAUGHT: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    /// The four bytes `mov rax, [rax + 0x50]` that fault in the test below.
    const LOAD: [u8; 4] = [0x48, 0x8b, 0x40, 0x50];

    unsafe extern "system" fn step_over(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes valid exception pointers.
        let (record, context) = unsafe { (&*(*info).ExceptionRecord, &mut *(*info).ContextRecord) };
        if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION
            || diagnostic_bytes(context.Rip as usize) != Some(LOAD)
            || CAUGHT.with_borrow(Option::is_none)
        {
            return 0;
        }
        let mut lines = Vec::new();
        describe(record, context, |l| lines.push(l.to_owned()));
        CAUGHT.set(Some(lines));
        context.Rip += LOAD.len() as u64;
        -1
    }

    /// The system's own record of such a fault is what the report goes by.
    #[test]
    fn a_real_fault_is_described() {
        let mut scene = Scene::new();
        scene.record[1] |= 1 << 51;
        CAUGHT.set(Some(Vec::new()));
        // SAFETY: the handler only takes this thread's fault at that load.
        let handler = unsafe { AddVectoredExceptionHandler(1, Some(step_over)) };
        // SAFETY: the load faults and is stepped over; only rax changes.
        unsafe {
            std::arch::asm!(
                "mov rax, [{record} + 8]",
                ".byte 0x48, 0x8b, 0x40, 0x50",
                record = in(reg) scene.record.as_ptr(),
                out("rax") _,
            );
            RemoveVectoredExceptionHandler(handler);
        }
        let lines = CAUGHT.take().unwrap();
        assert!(
            lines[0].ends_with(&format!(
                "is the address {:#x} (read-write) with bit 51 set",
                scene.at()
            )),
            "{lines:?}"
        );
        assert!(
            lines[1].ends_with("holds the same damaged value"),
            "{lines:?}"
        );
    }
}
