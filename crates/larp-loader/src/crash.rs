//! Names the faulting code when title code crashes.
//!
//! A vectored handler sees every exception first, so it only prints the
//! kinds that end a process (access violations and the like, and
//! breakpoints: titles assert with `int3`, fatal without a debugger) as
//! first-chance, since a handler may still take them (ntdll's loader does
//! with its own probes). What nobody handles, of any kind (an uncaught C++
//! exception too), is reported from the unhandled-exception filter
//! (`report_unhandled`, which the runtime calls ahead of the title's own)
//! and appended to the crash log, with the title's last debug output, which
//! often states the reason. Panics of ours go to the crash log too.

use std::fmt::{self, Write as _};
use std::io::Write;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{
    EXCEPTION_ACCESS_VIOLATION, EXCEPTION_BREAKPOINT, EXCEPTION_ILLEGAL_INSTRUCTION,
    EXCEPTION_INT_DIVIDE_BY_ZERO, EXCEPTION_PRIV_INSTRUCTION, EXCEPTION_STACK_OVERFLOW, HMODULE,
};

use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, CONTEXT, EXCEPTION_POINTERS, EXCEPTION_RECORD, M128A,
    RtlLookupFunctionEntry, RtlVirtualUnwind, SetUnhandledExceptionFilter, UNW_FLAG_NHANDLER,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadStackLimits;

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
/// Frames listed per report.
pub(crate) const MAX_FRAMES: usize = 40;

/// The file crash reports are appended to, besides being printed.
static LOG: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
/// The same file, opened before any crash: opening a path can allocate. It
/// exists from then on, empty until something is reported.
static SEH_LOG: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

/// Also appends every unhandled-exception report and panic to `file`, so a
/// crash can be read after the console is gone.
pub fn log_crashes_to(file: std::path::PathBuf) {
    if LOG.set(file).is_ok() {
        if let Some(handle) = LOG.get().and_then(|path| open_crash_log(path).ok()) {
            let _ = SEH_LOG.set(handle);
        }
        let print = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            print(info);
            append_to_log(&format!(
                "larp: panic on thread {:?}: {info}\n{}",
                std::thread::current().name().unwrap_or("?"),
                title_output()
            ));
        }));
    }
}

/// Prints a trapped import or other non-exception failure and appends it to
/// the crash log even if the launcher closed its stderr pipe.
pub fn log_crash(text: &str) {
    let text = format!("{text}\n{}", title_output());
    let _ = std::io::stderr().write_all(text.as_bytes());
    append_to_log(&text);
}

fn open_crash_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

fn append_to_log(text: &str) {
    let Some(file) = LOG.get() else { return };
    let _turn = record_turn();
    if let Ok(mut f) = open_crash_log(file) {
        write_header(&mut f);
        let _ = writeln!(f, "{text}");
    }
}

/// Keeps the records of threads that fail together from mixing in the file.
/// The wait has an end: the thread that has the turn may have faulted again.
fn record_turn() -> Option<std::sync::MutexGuard<'static, ()>> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    for _ in 0..200 {
        match TURN.try_lock() {
            Ok(turn) => return Some(turn),
            Err(std::sync::TryLockError::Poisoned(turn)) => return Some(turn.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
    None
}

fn write_header(file: &mut dyn Write) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    report_line(file, format_args!("unix time {now}, process {}", std::process::id()));
}

/// The title's last debug messages, kept for crash reports.
static SAID: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
const SAID_MESSAGES: usize = 8;

/// Keeps a debug message (possibly multiline) for the next crash report.
pub fn note_title_output(message: &str) {
    if message.is_empty() {
        return;
    }
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() == SAID_MESSAGES {
        said.pop_front();
    }
    said.push_back(message.to_owned());
}

/// The kept lines, one per report line; nothing if another thread holds
/// them (it may be the one that faulted).
fn title_output() -> String {
    let Ok(said) = SAID.try_lock() else {
        return String::new();
    };
    format_title_output(said.iter().map(String::as_str))
}

// The launcher reads stderr and the crash log one line at a time. A continuation
// of an OutputDebugString message must never look like a new fault header.
fn title_lines<'a>(messages: impl Iterator<Item = &'a str>) -> impl Iterator<Item = &'a str> {
    messages
        .flat_map(str::lines)
        .flat_map(|line| line.split('\r'))
}

fn format_title_output<'a>(messages: impl Iterator<Item = &'a str>) -> String {
    let mut output = String::new();
    for line in title_lines(messages) {
        output.push_str("  title said: ");
        output.push_str(line);
        output.push('\n');
    }
    output
}

/// Install only the final crash reporter for tools that run the GPU driver
/// without loading the title. Do not intercept handled exceptions or emulate
/// any title instructions during offline shader compilation.
pub fn report_unhandled_crashes() {
    unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched.
        unsafe { report_unhandled(info) };
        EXCEPTION_CONTINUE_SEARCH
    }
    // SAFETY: the callback is valid until process exit and continues the
    // system's normal exception handling after reporting.
    unsafe { SetUnhandledExceptionFilter(Some(filter)) };
}

/// Installs the handlers; call once before running title code.
pub fn report_crashes() {
    // SAFETY: the handler stays valid for the process lifetime.
    unsafe { AddVectoredExceptionHandler(0, Some(handler)) };
    // The title later installs its own filter and calls report_unhandled first.
    report_unhandled_crashes();
    #[cfg(feature = "diagnostics")]
    crate::tls_watch::install();
}

/// What the vectored handler reports as it happens.
const FATAL: [i32; 6] = [
    EXCEPTION_ACCESS_VIOLATION,
    EXCEPTION_ILLEGAL_INSTRUCTION,
    EXCEPTION_PRIV_INSTRUCTION,
    EXCEPTION_INT_DIVIDE_BY_ZERO,
    EXCEPTION_STACK_OVERFLOW,
    EXCEPTION_BREAKPOINT,
];

/// Fallback for instructions left by `console_insn::emulate`. Leave `clzero`
/// to that handler alone: it may have refused an unwritable cache line.
/// `monitorx`/`mwaitx` are wait hints, so a spin loop works with mwaitx as a yield.
unsafe fn emulate_amd_only(info: *mut EXCEPTION_POINTERS) -> bool {
    // SAFETY: the system passes valid exception pointers. The faulting
    // instruction's first byte was readable when the CPU fetched it, and
    // with it the rest of its page; that it still is rests on the title
    // not unmapping or protecting code another of its threads is running
    // (as `console_insn::emulate`, which reads it first, rests on it).
    unsafe {
        let record = &*(*info).ExceptionRecord;
        let context = &mut *(*info).ContextRecord;
        if record.ExceptionCode != EXCEPTION_ILLEGAL_INSTRUCTION {
            return false;
        }
        let code = context.Rip as *const u8;
        // Only bytes inside the faulting instruction's page are read, by
        // every form below: the next page may not be mapped, and an
        // instruction the CPU refused may be one byte long.
        let room = 0x1000 - (context.Rip as usize & 0xfff);
        let mut bytes = [0u8; 32];
        let n = room.min(bytes.len());
        std::ptr::copy_nonoverlapping(code, bytes.as_mut_ptr(), n);
        match bytes[..n] {
            [0x0f, 0x01, 0xfa, ..] => {}
            [0x0f, 0x01, 0xfb, ..] => std::thread::yield_now(),
            _ => {
                if let Some(pass) = clwb_loop(&bytes[..n])
                    && let Some(end) =
                        clwb_loop_end(*gpr(context, pass.base), *gpr(context, pass.limit))
                {
                    // A whole write-back loop in one exception (see `clwb_loop`).
                    let limit = *gpr(context, pass.limit);
                    *gpr(context, pass.base) = end;
                    let flags = cmp_flags(end, limit);
                    context.EFlags = context.EFlags & !CMP_FLAGS | flags;
                    context.Rip += pass.len as u64;
                    return true;
                }
                if let Some(len) = clwb_len(&bytes[..n]) {
                    // A write-back hint: the PC's memory is coherent, so it has nothing to do.
                    context.Rip += len as u64;
                    return true;
                }
                let Some(len) = sse4a(&bytes[..n], &mut context.Anonymous.FltSave.XmmRegisters) else {
                    return false;
                };
                context.Rip += len as u64;
                return true;
            }
        }
        context.Rip += 3;
    }
    true
}

/// `clwb m8` (`66 [rex] 0f ae /6`, a memory operand), which Intel CPUs before
/// Ice Lake lack: its length, or `None` for any other instruction or one
/// that does not end inside `code` (the bytes read of the faulting page).
fn clwb_len(code: &[u8]) -> Option<usize> {
    let at = if *code.get(1)? & 0xf0 == 0x40 { 2 } else { 1 };
    if *code.first()? != 0x66 || code.get(at..at + 2)? != [0x0f, 0xae] {
        return None;
    }
    let modrm = *code.get(at + 2)?;
    let (mode, rm) = (modrm >> 6, modrm & 7);
    if mode == 3 || (modrm >> 3) & 7 != 6 {
        return None;
    }
    let mut len = at + 3;
    let mut base = rm;
    if rm == 4 {
        base = *code.get(len)? & 7;
        len += 1;
    }
    len += match mode {
        0 if rm == 5 || (rm == 4 && base == 5) => 4,
        1 => 1,
        2 => 4,
        _ => 0,
    };
    (len <= code.len()).then_some(len)
}

/// A `clwb` write-back loop as the title's compilers build it, one cache line a
/// pass (`base` and `limit` any registers):
///
/// ```text
/// top: clwb [base]
///      add  base, 0x40
///      cmp  base, limit
///      jbe  top
/// ```
///
/// An exception costs about a microsecond and the title writes back whole
/// buffers this way while it loads, so the loop is done in one: `clwb` has
/// nothing to do on the PC, `base` ends past `limit` as the last pass leaves it.
struct ClwbLoop {
    base: u8,
    limit: u8,
    /// Bytes from `clwb` to the instruction after `jbe`.
    len: usize,
}

/// The `base` a [`clwb_loop`] leaves when it ends without `add base, 0x40`
/// carrying past `u64::MAX`, or `None` if it would (the loop is then left to
/// the processor, its `clwb` done alone).
fn clwb_loop_end(base: u64, limit: u64) -> Option<u64> {
    let step = if base <= limit {
        ((limit - base) / 64 + 1).checked_mul(64)?
    } else {
        64
    };
    let end = base.checked_add(step)?;
    (end > limit).then_some(end)
}

fn clwb_loop(code: &[u8]) -> Option<ClwbLoop> {
    // clwb [base]: 66 [40|41] 0f ae, ModRM mod 00, reg 6, no SIB or displacement.
    let (rex, at) = match code.get(1)? {
        0x40 | 0x41 => (code[1], 2),
        _ => (0, 1),
    };
    if *code.first()? != 0x66 || code.get(at..at + 2)? != [0x0f, 0xae] {
        return None;
    }
    let modrm = *code.get(at + 2)?;
    let rm = modrm & 7;
    if modrm >> 6 != 0 || (modrm >> 3) & 7 != 6 || rm == 4 || rm == 5 {
        return None;
    }
    let base = rm | (rex & 1) << 3;
    // add base, 0x40: REX.W(+B) 83 /0 ib.
    let add = at + 3;
    if *code.get(add..add + 4)? != [0x48 | base >> 3, 0x83, 0xc0 | (base & 7), 0x40] {
        return None;
    }
    // cmp base, limit: REX.W 39 /r with base in r/m.
    let cmp = add + 4;
    let &[cmp_rex @ 0x48..=0x4f, 0x39, cmp_modrm] = code.get(cmp..cmp + 3)? else {
        return None;
    };
    if cmp_modrm >> 6 != 3 || (cmp_modrm & 7 | (cmp_rex & 1) << 3) != base {
        return None;
    }
    let limit = (cmp_modrm >> 3) & 7 | (cmp_rex & 4) << 1;
    // jbe top.
    let jump = cmp + 3;
    let len = jump + 2;
    if *code.get(jump)? != 0x76 || i64::from(*code.get(jump + 1)? as i8) != -(len as i64) {
        return None;
    }
    (limit != base).then_some(ClwbLoop { base, limit, len })
}

/// The general register numbered `n` as instructions encode it.
fn gpr(context: &mut CONTEXT, n: u8) -> &mut u64 {
    match n & 15 {
        0 => &mut context.Rax,
        1 => &mut context.Rcx,
        2 => &mut context.Rdx,
        3 => &mut context.Rbx,
        4 => &mut context.Rsp,
        5 => &mut context.Rbp,
        6 => &mut context.Rsi,
        7 => &mut context.Rdi,
        8 => &mut context.R8,
        9 => &mut context.R9,
        10 => &mut context.R10,
        11 => &mut context.R11,
        12 => &mut context.R12,
        13 => &mut context.R13,
        14 => &mut context.R14,
        _ => &mut context.R15,
    }
}

/// The status flags `cmp a, b` leaves (CF, PF, AF, ZF, SF, OF) as `EFLAGS` bits.
fn cmp_flags(a: u64, b: u64) -> u32 {
    let r = a.wrapping_sub(b);
    u32::from(a < b)
        | u32::from((r as u8).count_ones().is_multiple_of(2)) << 2
        | (((a ^ b ^ r) >> 4) as u32 & 1) << 4
        | u32::from(r == 0) << 6
        | ((r >> 63) as u32) << 7
        | ((((a ^ b) & (a ^ r)) >> 63) as u32) << 11
}
const CMP_FLAGS: u32 = 0x8d5;

/// SSE4a's `extrq`/`insertq` (register forms, the only ones there are) on
/// the saved XMM registers; returns the instruction's length, or `None`
/// for any other instruction or one that does not end inside `code` (the
/// bytes read of the faulting page).
fn sse4a(code: &[u8], xmm: &mut [M128A; 16]) -> Option<usize> {
    let b = |i: usize| code.get(i).copied();
    let prefix = b(0)?;
    if !matches!(prefix, 0x66 | 0xf2) {
        return None;
    }
    let (rex, at) = if b(1)? & 0xf0 == 0x40 {
        (b(1)?, 2)
    } else {
        (0, 1)
    };
    if b(at)? != 0x0f || !matches!(b(at + 1)?, 0x78 | 0x79) {
        return None;
    }
    let modrm = b(at + 2)?;
    if modrm >> 6 != 3 {
        return None;
    }
    let dst = usize::from((modrm >> 3) & 7 | (rex & 4) << 1);
    let src = usize::from(modrm & 7 | (rex & 1) << 3);
    let immediate = b(at + 1)? == 0x78;
    let (fields, len) = if immediate {
        ((b(at + 3)?, b(at + 4)?), at + 5)
    } else {
        // extrq reads its fields from src's low half, insertq from its high.
        let f = if prefix == 0x66 { xmm[src].Low } else { xmm[src].High as u64 };
        ((f as u8, (f >> 8) as u8), at + 3)
    };
    let (n, at_bit) = (u32::from(fields.0 & 63), u32::from(fields.1 & 63));
    let bits = if n == 0 { 64 } else { n };
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    if prefix == 0x66 {
        // extrq: register form takes its fields from src, works on dst.
        if immediate && (modrm >> 3) & 7 != 0 {
            return None;
        }
        let target = if immediate { src } else { dst };
        xmm[target].Low = (xmm[target].Low >> at_bit) & mask;
    } else {
        let value = (xmm[src].Low & mask) << at_bit;
        xmm[dst].Low = xmm[dst].Low & !(mask << at_bit) | value;
    }
    Some(len)
}

pub(crate) unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: the system passes valid exception pointers.
    let fault = unsafe { &*(*info).ExceptionRecord };
    if fault.ExceptionCode == EXCEPTION_ACCESS_VIOLATION
        // SAFETY: the faulting thread's context for this exception.
        && crate::parachute_guard::recover(fault, unsafe { &mut *(*info).ContextRecord })
    {
        return -1; // EXCEPTION_CONTINUE_EXECUTION
    }
    if fault.ExceptionCode == EXCEPTION_BREAKPOINT
        // SAFETY: the faulting thread's context for this exception.
        && crate::frame_batch_take::recover(fault, unsafe { &mut *(*info).ContextRecord })
    {
        return -1; // EXCEPTION_CONTINUE_EXECUTION
    }
    // an instruction of the console's CPU this one lacks: emulated, the title goes on
    if fault.ExceptionCode == EXCEPTION_ILLEGAL_INSTRUCTION {
        // SAFETY: the faulting thread's context, for the exception being dispatched.
        let r = unsafe { crate::console_insn::emulate(&mut *(*info).ContextRecord) };
        if r != 0 {
            return r;
        }
    }
    // SAFETY: the system passes valid exception pointers.
    if unsafe { emulate_amd_only(info) } {
        return -1; // EXCEPTION_CONTINUE_EXECUTION
    }
    if FATAL.contains(&fault.ExceptionCode) {
        // SAFETY: as above.
        unsafe { report("first-chance exception", info, false) };
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// For an unhandled-exception filter: reports the exception that is about
/// to end the process, and appends it to the crash log.
///
/// # Safety
/// `info` comes from the system, for an exception being dispatched.
pub unsafe fn report_unhandled(info: *const EXCEPTION_POINTERS) {
    // SAFETY: forwarded from the caller.
    unsafe { report("unhandled exception", info, true) };
}

/// Diagnostic pointers may be stale. Let Windows check the source range and
/// discard partial reads instead of faulting again inside the crash reporter.
fn diagnostic_read(address: usize, bytes: &mut [u8]) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    if address == 0 || address.checked_add(bytes.len()).is_none() {
        return false;
    }
    let mut copied = 0;
    // SAFETY: the destination is a writable slice. Windows checks the source.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const _,
            bytes.as_mut_ptr().cast(),
            bytes.len(),
            &mut copied,
        )
    };
    ok != 0 && copied == bytes.len()
}

pub(crate) fn diagnostic_bytes<const N: usize>(address: usize) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    diagnostic_read(address, &mut bytes).then_some(bytes)
}

/// Text made where it is printed. The faulting thread may have faulted in the
/// allocator, or hold its lock: a report that allocates then faults or waits
/// again, without end. Nothing the report calls may allocate.
pub(crate) struct Show<F: Fn(&mut fmt::Formatter<'_>) -> fmt::Result>(pub(crate) F);

impl<F: Fn(&mut fmt::Formatter<'_>) -> fmt::Result> fmt::Display for Show<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0(f)
    }
}

/// Up to one x86 instruction, without probing beyond the faulting page.
fn instruction_bytes(at: usize) -> impl fmt::Display {
    Show(move |f| {
        let mut buffer = [0; 15];
        let n = (0x1000 - (at & 0xfff)).min(buffer.len());
        let bytes = &mut buffer[..n];
        if !diagnostic_read(at, bytes) {
            return f.write_str("unreadable");
        }
        for (i, byte) in bytes.iter().enumerate() {
            write!(f, "{}{byte:02x}", if i == 0 { "" } else { " " })?;
        }
        Ok(())
    })
}

/// A string found at an address.
struct Found {
    bytes: [u8; 1024],
    len: usize,
}

impl Found {
    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for part in self.bytes().utf8_chunks() {
            f.write_str(part.valid())?;
            if !part.invalid().is_empty() {
                f.write_char(char::REPLACEMENT_CHARACTER)?;
            }
        }
        Ok(())
    }
}

/// Look for the NUL terminator in bounded chunks, never probing the next
/// page until we know we need it.
fn diagnostic_string(mut at: usize) -> Option<Found> {
    let mut found = Found {
        bytes: [0; 1024],
        len: 0,
    };
    while found.len < found.bytes.len() {
        let n = 64.min(found.bytes.len() - found.len).min(0x1000 - (at & 0xfff));
        let chunk = &mut found.bytes[found.len..found.len + n];
        if !diagnostic_read(at, chunk) {
            return None;
        }
        if let Some(end) = chunk.iter().position(|&b| b == 0) {
            found.len += end;
            return Some(found);
        }
        found.len += n;
        at = at.checked_add(n)?;
    }
    None
}

/// MSVC's code for a C++ throw, and its magic first parameter.
const CPP_EXCEPTION: i32 = 0xE06D_7363_u32 as i32;
const CPP_MAGIC: usize = 0x1993_0520;

/// MSVC rethrows have no ThrowInfo. Otherwise use the first catchable
/// type for the name, even when the object or an optional base is unreadable.
fn thrown(p: &[usize]) -> impl fmt::Display {
    Show(move |f| {
        let [CPP_MAGIC, object, info, image, ..] = *p else {
            return f.write_str("unknown type");
        };
        if info == 0 {
            return f.write_str("rethrow");
        }
        if image == 0 {
            return f.write_str("unknown type");
        }
        throw_detail(f, object, info, image).unwrap_or_else(|| f.write_str("unknown type"))
    })
}

/// `None` if there is no type to name, with nothing written then.
fn throw_detail(
    f: &mut fmt::Formatter<'_>,
    object: usize,
    info: usize,
    image: usize,
) -> Option<fmt::Result> {
    let word = |at| diagnostic_bytes(at).map(u32::from_le_bytes);
    let rva = |at| {
        let offset = word(at)?;
        if offset == 0 {
            return None;
        }
        image.checked_add(offset as usize)
    };
    // ThrowInfo +12 names the catchable type array (count, then RVAs).
    let types = rva(info.checked_add(12)?)?;
    let count = word(types)? as usize;
    if count == 0 {
        return None;
    }
    let catchable = |i: usize| {
        let kind = rva(types.checked_add(4 + 4 * i)?)?;
        let descriptor = rva(kind.checked_add(4)?)?;
        let name = diagnostic_string(descriptor.checked_add(16)?)?;
        Some((kind, name))
    };
    let (kind, first) = catchable(0)?;
    if let Err(e) = write!(f, "{first}") {
        return Some(Err(e));
    }
    if object == 0 {
        return Some(Ok(()));
    }
    if matches!(first.bytes(), b".H" | b".I" | b".J" | b".K") {
        return Some(word(object).map_or(Ok(()), |value| write!(f, " = {value:#010x}")));
    }

    // Bound the search even if the array count was damaged. A derived type
    // may have another base before std::exception. Its PMD gives the byte
    // displacement (+8). Skip virtual bases (+12 != -1) and their tables.
    const STD_EXCEPTION: &[u8] = b".?AVexception@std@@";
    let message = || {
        let base = if first.bytes() == STD_EXCEPTION {
            kind
        } else {
            (1..count.min(64)).find_map(|i| {
                let (base, name) = catchable(i)?;
                (name.bytes() == STD_EXCEPTION).then_some(base)
            })?
        };
        if word(base.checked_add(12)?)? != u32::MAX {
            return None;
        }
        let displacement = word(base.checked_add(8)?)? as i32;
        let message_ptr = object
            .checked_add_signed(displacement as isize)?
            .checked_add(size_of::<usize>())?;
        diagnostic_string(usize::from_le_bytes(diagnostic_bytes(message_ptr)?))
    };
    Some(message().map_or(Ok(()), |text| write!(f, ": {text}")))
}

/// Gathers a line, so that a line another thread logs meanwhile cannot land
/// inside it. One longer than this goes out in pieces.
struct Line<'a> {
    out: &'a mut dyn Write,
    bytes: [u8; 512],
    len: usize,
}

impl Line<'_> {
    // A closed stderr pipe must not panic in an exception callback.
    fn flush(&mut self) {
        let _ = self.out.write_all(&self.bytes[..self.len]);
        self.len = 0;
    }
}

impl fmt::Write for Line<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for &byte in text.as_bytes() {
            if self.len == self.bytes.len() {
                self.flush();
            }
            self.bytes[self.len] = byte;
            self.len += 1;
        }
        Ok(())
    }
}

fn report_line(out: &mut dyn Write, line: fmt::Arguments<'_>) {
    let mut gathered = Line {
        out,
        bytes: [0; 512],
        len: 0,
    };
    let _ = writeln!(gathered, "{line}");
    gathered.flush();
}

/// Standard error without `std`'s lock, which the interrupted thread or the
/// logger may hold.
struct SehStderr;

impl Write for SehStderr {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(kind: u32) -> *mut c_void;
            fn WriteFile(
                handle: *mut c_void,
                buf: *const u8,
                size: u32,
                written: *mut u32,
                overlapped: *mut c_void,
            ) -> i32;
        }
        let mut written = 0;
        // SAFETY: the buffer and count live through the synchronous write.
        // Windows rejects absent or closed standard handles.
        let ok = unsafe {
            WriteFile(
                GetStdHandle(-12i32 as u32),
                bytes.as_ptr(),
                bytes.len().min(u32::MAX as usize) as u32,
                &mut written,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(written as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Makes the report once for each place it goes to, so that none of it has to
/// be kept. The file first: writing to a pipe nobody reads does not return.
fn report_to_sinks(
    file: Option<&mut dyn Write>,
    stderr: &mut dyn Write,
    mut emit: impl FnMut(&mut dyn Write),
) {
    if let Some(file) = file {
        let _turn = record_turn();
        write_header(file);
        emit(file);
        let _ = file.write_all(b"\n");
    }
    emit(stderr);
}

/// At a title assertion the texture-request lists can show how wide a
/// corrupting write was. Both the slot and the block may already be stale.
fn report_tls(array: usize, index: u32, mut line: impl FnMut(fmt::Arguments<'_>)) {
    if array == 0 {
        return;
    }
    let Some(block) = array
        .checked_add(index as usize * size_of::<usize>())
        .and_then(diagnostic_bytes)
        .map(usize::from_le_bytes)
        .filter(|&block| block != 0)
    else {
        return;
    };
    // Derive the watch evidence from these same checked reads. An
    // unreadable word neither triggers the watch nor requires a retry.
    let offset = |i: usize| 0x180 + 8 * i;
    let words: [Option<u64>; 10] = std::array::from_fn(|i| {
        let word = block.checked_add(offset(i)).and_then(diagnostic_bytes)?;
        Some(u64::from_le_bytes(word))
    });
    let listed = Show(|f| {
        words.iter().try_for_each(|word| match word {
            Some(word) => write!(f, " {word:#x}"),
            None => f.write_str(" unreadable"),
        })
    });
    line(format_args!(
        "  the title's thread-local block at {block:#x}, +0x180 to +0x1c8:{listed}"
    ));
    // This line allocates, in a diagnostics build only.
    #[cfg(feature = "diagnostics")]
    {
        let small = words.iter().enumerate().any(|(i, word)| {
            word.is_some_and(|word| crate::tls_watch::watched_small_value(offset(i), word))
        });
        line(format_args!("{}", crate::tls_watch::at_assertion(small)));
    }
}

/// # Safety
/// See [`report_unhandled`].
unsafe fn report(what: &str, info: *const EXCEPTION_POINTERS, to_file: bool) {
    // SAFETY: the system passes valid exception pointers.
    let (record, context) = unsafe { (&*(*info).ExceptionRecord, &*(*info).ContextRecord) };
    let mut file = SEH_LOG.get().filter(|_| to_file);
    report_to_sinks(
        file.as_mut().map(|f| f as &mut dyn Write),
        &mut SehStderr,
        |out| report_to(out, what, record, context, to_file),
    );
}

fn report_to(
    out: &mut dyn Write,
    what: &str,
    record: &EXCEPTION_RECORD,
    context: &CONTEXT,
    title_said: bool,
) {
    let code = record.ExceptionCode;
    let at = record.ExceptionAddress as usize;
    let p = record.ExceptionInformation;
    let detail = Show(|f| {
        if code == EXCEPTION_ACCESS_VIOLATION {
            let kind = match p[0] {
                0 => "read",
                1 => "write",
                _ => "execute",
            };
            write!(f, " ({kind} {:#x}: {})", p[1], memory_at(p[1]))
        } else if code == CPP_EXCEPTION && record.NumberParameters >= 4 && p[0] == CPP_MAGIC {
            write!(f, " (C++ {} thrown)", thrown(&p))
        } else if code == EXCEPTION_ILLEGAL_INSTRUCTION || code == EXCEPTION_PRIV_INSTRUCTION {
            write!(f, " (code {})", instruction_bytes(at))
        } else {
            Ok(())
        }
    });
    // Printed line by line: a fault while unwinding must not lose the lines
    // before it.
    let mut line = |l: fmt::Arguments<'_>| report_line(out, l);
    line(format_args!(
        "larp: {what} {:#010x} at {}{detail}",
        code as u32,
        location(at)
    ));
    line(format_args!(
        "  rax {:#x} rbx {:#x} rcx {:#x} rdx {:#x} rsi {:#x} rdi {:#x} rsp {:#x} rbp {:#x}",
        context.Rax,
        context.Rbx,
        context.Rcx,
        context.Rdx,
        context.Rsi,
        context.Rdi,
        context.Rsp,
        context.Rbp
    ));
    line(format_args!(
        "  r8 {:#x} r9 {:#x} r10 {:#x} r11 {:#x} r12 {:#x} r13 {:#x} r14 {:#x} r15 {:#x}",
        context.R8,
        context.R9,
        context.R10,
        context.R11,
        context.R12,
        context.R13,
        context.R14,
        context.R15
    ));
    let (low, high) = stack_bounds();
    walk_frames(*context, low, high, |i, pc| {
        line(format_args!("  #{i:<2} {}", location(pc as usize)));
    });
    crate::bad_pointer::describe(record, context, &mut line);
    if code == EXCEPTION_BREAKPOINT && let Some(index) = crate::tls::title_tls_index() {
        let array: usize;
        // SAFETY: the thread's TLS array pointer, a plain load.
        unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly, preserves_flags)) };
        report_tls(array, index, &mut line);
    }
    if title_said && let Ok(said) = SAID.try_lock() {
        for text in title_lines(said.iter().map(String::as_str)) {
            line(format_args!("  title said: {text}"));
        }
    }
}

/// Return addresses of the faulting thread's frames, from the faulting
/// instruction up, by the unwind data of each image (the Windows loader
/// registered it for title images too). Code without unwind data (our
/// thunks, leaf functions) is taken to have its return address at `rsp`.
#[cfg(feature = "diagnostics")]
pub(crate) fn unwind(context: CONTEXT) -> Vec<u64> {
    let (low, high) = stack_bounds();
    let mut frames = Vec::with_capacity(MAX_FRAMES);
    unwind_into(context, low, high, &mut frames);
    frames
}

fn stack_bounds() -> (usize, usize) {
    let (mut low, mut high) = (0, 0);
    // SAFETY: writes the current thread's stack bounds.
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    (low, high)
}

/// A `CONTEXT` at the 16-byte alignment the unwind and capture functions need.
#[repr(C, align(16))]
pub(crate) struct Aligned16(pub(crate) CONTEXT);

/// The frames of any thread of the process, its stack being `low..high`;
/// pushes no more than `MAX_FRAMES`, so it does not allocate when `frames`
/// has that capacity (another thread may be suspended holding the heap).
pub(crate) fn unwind_into(context: CONTEXT, low: usize, high: usize, frames: &mut Vec<u64>) {
    walk_frames(context, low, high, |_, pc| frames.push(pc));
}

/// Calls `frame_at` with each frame's number and address.
fn walk_frames(context: CONTEXT, low: usize, high: usize, mut frame_at: impl FnMut(usize, u64)) {
    // `RtlVirtualUnwind` writes the context with 16-byte aligned stores, and
    // windows-sys declares `CONTEXT` without that alignment: a by-value copy on
    // the stack can land 8 bytes off and fault (seen in a debug build).
    let mut aligned = Aligned16(context);
    let context = &mut aligned.0;
    frame_at(0, context.Rip);
    for i in 1..MAX_FRAMES {
        // Stop where reading the stack would fault inside this handler.
        let rsp = context.Rsp as usize;
        let Some(rsp_end) = rsp.checked_add(8) else {
            break;
        };
        if rsp < low || rsp_end > high {
            break;
        }
        let mut image = 0;
        // SAFETY: looks up the function table entry covering `Rip`, if any.
        let entry = unsafe { RtlLookupFunctionEntry(context.Rip, &mut image, null_mut()) };
        if entry.is_null() {
            // A damaged stack pointer can be unaligned or point into an
            // uncommitted page even within the recorded stack bounds.
            let Some(bytes) = diagnostic_bytes(rsp) else {
                break;
            };
            context.Rip = u64::from_le_bytes(bytes);
            context.Rsp = rsp_end as u64;
        } else {
            let (mut data, mut frame) = (null_mut(), 0);
            // SAFETY: `entry` belongs to `image`; the context is our copy.
            unsafe {
                RtlVirtualUnwind(
                    UNW_FLAG_NHANDLER,
                    image,
                    context.Rip,
                    entry,
                    context,
                    &mut data,
                    &mut frame,
                    null_mut(),
                )
            };
        }
        if context.Rip == 0 {
            break;
        }
        frame_at(i, context.Rip);
    }
}

/// `module+rva`, or the bare address.
pub fn locate(address: usize) -> String {
    location(address).to_string()
}

fn location(address: usize) -> impl fmt::Display {
    Show(move |f| match module_of(address) {
        Some(module) => write!(f, "{module}"),
        None => write!(f, "{address:#x}"),
    })
}

fn module_of(address: usize) -> Option<impl fmt::Display> {
    let mut module: HMODULE = std::ptr::null_mut();
    // SAFETY: looks up the module containing `address`; no reference taken.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            address as *const u16,
            &mut module,
        )
    };
    if found == 0 {
        return None;
    }
    Some(Show(move |f| {
        let mut path = [0u16; 260];
        // SAFETY: `module` is a loaded module; the buffer length is passed.
        let len = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) };
        let path = &path[..len as usize];
        let name = path.rsplit(|&c| c == u16::from(b'\\')).next().unwrap_or(path);
        for c in char::decode_utf16(name.iter().copied()) {
            f.write_char(c.unwrap_or(char::REPLACEMENT_CHARACTER))?;
        }
        write!(f, "+{:#x}", address.wrapping_sub(module as usize))
    }))
}

/// The protection of the memory committed at `address`, `None` where there
/// is none.
pub(crate) fn committed_at(address: usize) -> Option<impl fmt::Display> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: a zeroed MEMORY_BASIC_INFORMATION is valid.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: reads the address space's bookkeeping, not `address` itself.
    let n = unsafe { VirtualQuery(address as *const _, &mut info, size_of_val(&info)) };
    (n != 0 && info.State == MEM_COMMIT).then(|| memory_at(address))
}

/// What is at `address`, for an access violation there: nothing, memory
/// reserved but never committed, a guard page, or the protection the access
/// broke (with the module, for an image's pages). Each points at a different
/// cause: a wild pointer, an allocation whose commit failed, a stack
/// overrun, a write to code or constants.
fn memory_at(address: usize) -> impl fmt::Display {
    use windows_sys::Win32::System::Memory::{
        MEM_FREE, MEM_IMAGE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE,
        PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD,
        PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
    };
    Show(move |f| {
        // SAFETY: a zeroed MEMORY_BASIC_INFORMATION is valid.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: reads the address space's bookkeeping, not `address` itself.
        let n = unsafe { VirtualQuery(address as *const _, &mut info, size_of_val(&info)) };
        if n == 0 {
            // Above the process's address space: Windows reports a
            // non-canonical address as all ones.
            return f.write_str("outside the address space");
        }
        let name = match info.State {
            MEM_FREE => return f.write_str("nothing mapped there"),
            MEM_RESERVE => return f.write_str("reserved, never committed"),
            _ if info.Protect & PAGE_GUARD != 0 => return f.write_str("a guard page"),
            _ => match info.Protect & 0xff {
                PAGE_NOACCESS => "no access",
                PAGE_READONLY => "read-only",
                PAGE_READWRITE => "read-write",
                PAGE_WRITECOPY => "copy-on-write",
                PAGE_EXECUTE => "execute-only",
                PAGE_EXECUTE_READ => "read-execute",
                PAGE_EXECUTE_READWRITE => "read-write-execute",
                PAGE_EXECUTE_WRITECOPY => "copy-on-write, executable",
                _ => "",
            },
        };
        match name {
            "" => write!(f, "protection {:#x}", info.Protect)?,
            name => f.write_str(name)?,
        }
        match module_of(address) {
            Some(module) if info.Type == MEM_IMAGE => write!(f, ", in {module}"),
            _ => Ok(()),
        }
    })
}

#[cfg(test)]
mod clwb_loop_tests {
    use super::*;
    use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD};

    #[repr(align(32))]
    struct AlignedCode([u8; 32]);

    #[repr(align(16))]
    struct AlignedContext(CONTEXT);

    #[test]
    fn clzero_is_left_to_the_checked_emulator() {
        #[repr(align(64))]
        struct Line([u8; 64]);

        let mut code = Line([0xcc; 64]);
        code.0[..3].copy_from_slice(&[0x0f, 0x01, 0xfc]);
        let rip = code.0.as_ptr() as u64;
        let mut target = Line([0xa5; 64]);
        // SAFETY: zero is valid for both plain data structures.
        let mut record: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        record.ExceptionCode = EXCEPTION_ILLEGAL_INSTRUCTION;
        let mut ctx = AlignedContext(unsafe { std::mem::zeroed() });
        ctx.0.Rip = rip;
        ctx.0.Rax = 0;
        // SAFETY: a full readable decode window and a null target to refuse.
        assert_eq!(unsafe { crate::console_insn::emulate(&mut ctx.0) }, 0);
        assert_eq!(ctx.0.Rip, rip);

        // Use a writable sentinel so a regression fails an assertion safely.
        ctx.0.Rax = target.0.as_mut_ptr() as u64;
        let mut ptrs = EXCEPTION_POINTERS {
            ExceptionRecord: &mut record,
            ContextRecord: &mut ctx.0,
        };
        // SAFETY: both exception pointers and the instruction window are valid.
        assert!(!unsafe { emulate_amd_only(&mut ptrs) });
        assert_eq!(ctx.0.Rip, rip);
        assert_eq!(target.0, [0xa5; 64]);
        // SAFETY: the target is a full writable, aligned cache line.
        assert_eq!(unsafe { crate::console_insn::emulate(&mut ctx.0) }, -1);
        assert_eq!(ctx.0.Rip, rip + 3);
        assert_eq!(target.0, [0; 64]);
    }

    /// `base` and `limit` through one exception at the loop: the bytes
    /// stepped over and `base` after.
    fn run_loop(base: u64, limit: u64) -> (u64, u64) {
        // clwb [rax]; add rax, 0x40; cmp rax, rdx; jbe -13
        let mut code = AlignedCode([0xcc; 32]);
        let loop_bytes = [
            0x66, 0x0f, 0xae, 0x30, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x76, 0xf3,
        ];
        code.0[..loop_bytes.len()].copy_from_slice(&loop_bytes);

        let mut record: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        record.ExceptionCode = EXCEPTION_ILLEGAL_INSTRUCTION;

        let mut ctx = AlignedContext(unsafe { std::mem::zeroed() });
        ctx.0.Rip = code.0.as_ptr() as u64;
        ctx.0.Rax = base;
        ctx.0.Rdx = limit;

        let mut ptrs = EXCEPTION_POINTERS {
            ExceptionRecord: &mut record,
            ContextRecord: &mut ctx.0,
        };

        assert!(unsafe { emulate_amd_only(&mut ptrs) });
        (ctx.0.Rip - code.0.as_ptr() as u64, ctx.0.Rax)
    }

    /// A loop whose last `add` would carry past `u64::MAX` is not done in
    /// one (the processor would go round again from a small `base`): its
    /// `clwb` alone is stepped over and the processor runs the rest.
    #[test]
    fn clwb_loop_does_not_overflow_near_u64_max() {
        assert_eq!(run_loop(0x1000, 0x1080), (13, 0x10c0));
        assert_eq!(run_loop(0x10c0, 0x1080), (13, 0x1100));
        assert_eq!(run_loop(0, u64::MAX - 63), (4, 0));
        assert_eq!(run_loop(0, u64::MAX - 10), (4, 0));
        assert_eq!(run_loop(u64::MAX - 16, 0x100), (4, u64::MAX - 16));
    }

    /// One exception at the last `code.len()` bytes of a page whose next
    /// page is reserved and not committed: whether it was emulated, and the
    /// bytes stepped over. A read past the page would fault here.
    fn at_page_end(code: &[u8]) -> (bool, u64) {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // SAFETY: two pages reserved, the first committed; released below.
        let pages = unsafe { VirtualAlloc(std::ptr::null(), 0x2000, MEM_RESERVE, PAGE_NOACCESS) } as *mut u8;
        assert!(!pages.is_null());
        // SAFETY: the first page of the reservation.
        assert!(!unsafe { VirtualAlloc(pages.cast(), 0x1000, MEM_COMMIT, PAGE_READWRITE) }.is_null());
        // SAFETY: inside the committed page.
        let start = unsafe { pages.add(0x1000 - code.len()) };
        // SAFETY: as above, `code.len()` bytes to the page's end.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), start, code.len()) };

        // SAFETY: plain data, for which all zeros is a value.
        let mut record: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        record.ExceptionCode = EXCEPTION_ILLEGAL_INSTRUCTION;
        // SAFETY: as above.
        let mut ctx = AlignedContext(unsafe { std::mem::zeroed() });
        ctx.0.Rip = start as u64;
        ctx.0.Rax = 0x1000;
        let mut ptrs = EXCEPTION_POINTERS {
            ExceptionRecord: &mut record,
            ContextRecord: &mut ctx.0,
        };
        // SAFETY: valid exception pointers, and `Rip` at readable bytes
        // that run to the end of their page, which is what the handler is
        // given by the system.
        let done = unsafe { emulate_amd_only(&mut ptrs) };
        let stepped = ctx.0.Rip - start as u64;
        // SAFETY: the reservation made above.
        unsafe { VirtualFree(pages.cast(), 0, MEM_RELEASE) };
        (done, stepped)
    }

    /// A whole `clwb` in the last four bytes of a page is emulated: the
    /// bytes left in the page are what is read, not a fixed count.
    #[test]
    fn a_clwb_at_the_end_of_a_page_is_emulated() {
        assert_eq!(at_page_end(&[0x66, 0x0f, 0xae, 0x30]), (true, 4)); // clwb [rax]
        assert_eq!(at_page_end(&[0x66, 0x41, 0x0f, 0xae, 0x31]), (true, 5)); // clwb [r9]
    }

    /// An instruction the CPU refused in the last bytes of a page, with
    /// the next page not there, is read no further than the page: no fault
    /// of the handler's own, and nothing emulated.
    #[test]
    fn a_short_refused_instruction_at_the_end_of_a_page_is_not_read_past() {
        for code in [&[0x06][..], &[0x66], &[0x0f], &[0xf2], &[0x0f, 0x01], &[0x66, 0x0f], &[0x66, 0x41, 0x0f, 0x78]] {
            assert_eq!(at_page_end(code), (false, 0), "{code:02x?}");
        }
    }

    #[test]
    fn sse4a_needs_all_immediate_bytes_before_advancing() {
        let insertq = [0xf2, 0x45, 0x0f, 0x78, 0xc1, 8, 16];
        for n in 1..insertq.len() {
            assert_eq!(at_page_end(&insertq[..n]), (false, 0));
        }
        assert_eq!(at_page_end(&insertq), (true, 7));
        assert_eq!(at_page_end(&[0x66, 0x0f, 0x79, 0xc1]), (true, 4));
    }

    #[test]
    fn clwb_loop_ends_are_checked() {
        assert_eq!(clwb_loop_end(0x1000, 0x1080), Some(0x10c0));
        assert_eq!(clwb_loop_end(0x10c0, 0x1080), Some(0x1100));
        assert_eq!(clwb_loop_end(0, u64::MAX - 10), None);
        assert_eq!(clwb_loop_end(u64::MAX - 16, 0x100), None);
        assert_eq!(clwb_loop_end(u64::MAX - 63, u64::MAX), None);
        assert_eq!(clwb_loop_end(u64::MAX - 127, u64::MAX - 64), Some(u64::MAX - 63));
    }

    #[test]
    fn clwb_lengths_stay_inside_the_bytes_read() {
        assert_eq!(clwb_len(&[0x66, 0x41, 0x0f, 0xae, 0x31]), Some(5)); // clwb [r9]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x30]), Some(4)); // clwb [rax]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x70, 0x40]), Some(5)); // clwb [rax+0x40]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0xb0, 0, 1, 0, 0]), Some(8)); // [rax+disp32]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x34, 0x24]), Some(5)); // clwb [rsp]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x35, 0, 0, 0, 0]), Some(8)); // [rip+disp32]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x38]), None); // clflushopt, /7
        assert_eq!(clwb_len(&[0x0f, 0xae, 0x30]), None); // xsaveopt, no 66
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0xf0]), None); // register form
        // Cut off by the end of the page: no length past the bytes read.
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0xb0, 0, 1]), None);
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x34]), None);
        assert_eq!(clwb_len(&[0x66, 0x41, 0x0f]), None);
        assert_eq!(clwb_len(&[]), None);
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;

    // Track only the reporting thread. Other tests and the harness may
    // allocate concurrently. The counter itself uses constant native TLS.
    struct CountAllocations;
    thread_local! {
        static ALLOCS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    #[global_allocator]
    static ALLOCATOR: CountAllocations = CountAllocations;

    // SAFETY: forward all layouts and pointers unchanged to the system allocator.
    unsafe impl std::alloc::GlobalAlloc for CountAllocations {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            let _ = ALLOCS.try_with(|n| n.set(n.get().map(|v| v.saturating_add(1))));
            unsafe { std::alloc::System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            unsafe { std::alloc::System.dealloc(ptr, layout) }
        }
    }

    #[test]
    fn unhandled_report_uses_no_heap_and_preserves_crash_evidence() {
        // The hook, crash handle and title output are process-wide.
        const CHILD: &str = "LARP_TEST_SEH_LOG";
        let Some(path) = std::env::var_os(CHILD) else {
            let path = std::env::temp_dir().join(format!("larp-seh-{}.log", std::process::id()));
            let _ = std::fs::File::create_new(&path).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "crash::report_tests::unhandled_report_uses_no_heap_and_preserves_crash_evidence"])
                .env(CHILD, &path)
                .output().unwrap();
            let log = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(log.contains("larp: unhandled exception 0xc0000005 at "));
            assert!(log.contains("  #0  "));
            assert!(log.contains("  title said: first\n  title said: second\n"));
            assert!(log.contains("(C++ .J = 0x8007000e thrown)"));
            return;
        };
        log_crashes_to(path.clone().into());
        note_title_output("first\nsecond");
        let image = throw_image(&[(".J", 0)]);
        let value = 0x8007_000e_u32;
        // SAFETY: zero is valid for these structures. The zero stack pointer
        // stops the walk at the synthetic faulting frame.
        let mut record: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        let mut context: CONTEXT = unsafe { std::mem::zeroed() };
        record.ExceptionAddress = report_unhandled as *const () as *mut _;
        context.Rip = record.ExceptionAddress as u64;
        record.NumberParameters = 4;
        record.ExceptionInformation = parameters(&image, &raw const value as usize);
        for code in [
            EXCEPTION_ACCESS_VIOLATION,
            CPP_EXCEPTION,
            EXCEPTION_ILLEGAL_INSTRUCTION,
            EXCEPTION_STACK_OVERFLOW,
            0xc0000374u32 as i32,
        ] {
            record.ExceptionCode = code;
            let info = EXCEPTION_POINTERS {
                ExceptionRecord: &mut record,
                ContextRecord: &mut context,
            };
            ALLOCS.set(Some(0));
            // SAFETY: all pointers refer to live records and context above.
            unsafe {
                report("first-chance exception", &info, false);
                report_unhandled(&info);
            }
            assert_eq!(ALLOCS.replace(None), Some(0), "exception {code:#x}");
        }

        // A damaged pointer adds lines of its own (see `bad_pointer`).
        let object = 7u64;
        let good = &raw const object as u64;
        let bad = good | 1 << 51;
        let holder = [0x1111, bad, 0x2222];
        record.ExceptionCode = EXCEPTION_ACCESS_VIOLATION;
        record.ExceptionInformation[0] = 0;
        record.ExceptionInformation[1] = usize::MAX;
        context.Rax = bad;
        context.Rsi = holder.as_ptr() as u64;
        let info = EXCEPTION_POINTERS {
            ExceptionRecord: &mut record,
            ContextRecord: &mut context,
        };
        ALLOCS.set(Some(0));
        // SAFETY: as above.
        unsafe { report_unhandled(&info) };
        assert_eq!(ALLOCS.replace(None), Some(0), "damaged pointer");
        let log = std::fs::read_to_string(&path).unwrap();
        let from = log.rfind("larp: unhandled exception").unwrap();
        let wanted = [
            format!("\n  rax is the address {good:#x} (read-write) with bit 51 set\n"),
            format!(
                "\n    memory at rsi+0x8 ({:#x}) holds the same damaged value\n",
                context.Rsi + 8
            ),
            format!(" 0x1111 {bad:#x} 0x2222 "),
            "\n  title said: first\n  title said: second\n".to_owned(),
        ];
        for text in wanted {
            assert!(log[from..].contains(&text), "{text:?} is not in {log}");
        }

        // Threads that crash together write one record after the other.
        std::thread::scope(|threads| {
            for code in 1..=4 {
                threads.spawn(move || {
                    // SAFETY: zero is valid for these structures, as above.
                    let mut record: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
                    let mut context: CONTEXT = unsafe { std::mem::zeroed() };
                    record.ExceptionCode = code;
                    context.Rax = code as u64;
                    let info = EXCEPTION_POINTERS {
                        ExceptionRecord: &mut record,
                        ContextRecord: &mut context,
                    };
                    for _ in 0..5 {
                        // SAFETY: the pointers refer to the two above.
                        unsafe { report_unhandled(&info) };
                    }
                });
            }
        });
        let both = std::fs::read_to_string(&path).unwrap();
        let records: Vec<_> = both[log.len()..].split("unix time ").skip(1).collect();
        assert_eq!(records.len(), 20);
        for text in records {
            // Without the title's output if another thread was reading it.
            let lines: Vec<_> = text.lines().filter(|l| !l.starts_with("  title said: ")).collect();
            assert_eq!(lines.len(), 6, "{text}");
            let code = lines[1].strip_prefix("larp: unhandled exception 0x0000000").unwrap();
            assert!(lines[2].starts_with(&format!("  rax 0x{} ", &code[..1])), "{text}");
        }
    }

    #[test]
    fn assertion_tls_checks_the_slot_and_formats_each_word() {
        let mut block = [0u64; 0x1d0 / 8];
        block[0x180 / 8] = 0xab;
        block[0x1c8 / 8] = 0xcd;
        let address = block.as_ptr() as usize;
        let slots = [0, address, usize::MAX];
        let array = slots.as_ptr() as usize;
        let mut lines = Vec::new();
        for (base, index) in [(0, 1), (1, 0), (usize::MAX, 1), (array, 0)] {
            report_tls(base, index, |line| lines.push(line.to_string()));
        }
        assert!(lines.is_empty());
        report_tls(array, 1, |line| lines.push(line.to_string()));
        assert_eq!(
            lines[0],
            format!(
                "  the title's thread-local block at {address:#x}, +0x180 to +0x1c8: \
                 0xab 0x0 0x0 0x0 0x0 0x0 0x0 0x0 0x0 0xcd"
            )
        );
        lines.clear();
        report_tls(array, 2, |line| lines.push(line.to_string()));
        assert!(lines[0].ends_with(&" unreadable".repeat(10)));
    }

    fn leaf_frames(rsp: usize, low: usize, high: usize) -> Vec<u64> {
        // SAFETY: zero is a valid CONTEXT. Low PCs have no unwind entry.
        let mut context: CONTEXT = unsafe { std::mem::zeroed() };
        context.Rip = 0x1000;
        context.Rsp = rsp as u64;
        let mut frames = Vec::with_capacity(MAX_FRAMES);
        unwind_into(context, low, high, &mut frames);
        frames
    }

    #[test]
    fn leaf_unwind_keeps_the_fault_and_only_complete_return_addresses() {
        let stack = [0x2000u64, 0x3000];
        let base = stack.as_ptr() as usize;
        assert_eq!(leaf_frames(base, base, base + 16), [0x1000, 0x2000, 0x3000]);
        assert_eq!(leaf_frames(base, base, base + 15), [0x1000, 0x2000]);
        assert_eq!(leaf_frames(base, base + 1, base + 16), [0x1000]);
        assert_eq!(leaf_frames(usize::MAX - 3, 0, usize::MAX), [0x1000]);
        assert_eq!(leaf_frames(base + 1, base, base + 9), [0x1000, 0x20]);
    }

    #[test]
    fn title_output_quotes_every_line_of_each_message() {
        let messages = [
            "loading\r\nlarp: unimplemented import quoted.dll!f called\n\nnext",
            "unix time 19, process 42\rfinished\r\n",
        ];
        assert_eq!(
            format_title_output(messages.into_iter()),
            concat!(
                "  title said: loading\n",
                "  title said: larp: unimplemented import quoted.dll!f called\n",
                "  title said: \n",
                "  title said: next\n",
                "  title said: unix time 19, process 42\n",
                "  title said: finished\n",
            )
        );
    }

    #[test]
    fn file_pass_finishes_before_the_first_stderr_write() {
        struct Sink<'a>(&'a std::cell::Cell<usize>, bool);
        impl Write for Sink<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.1 {
                    assert_eq!(self.0.get(), 3, "incomplete report when stderr started");
                } else if bytes != b"\n" {
                    assert!(bytes.ends_with(b"\n"), "a line without its end");
                    self.0.set(self.0.get() + 1);
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let lines = std::cell::Cell::new(0);
        let mut file = Sink(&lines, false);
        let mut stderr = Sink(&lines, true);
        report_to_sinks(Some(&mut file), &mut stderr, |out| {
            report_line(out, format_args!("larp: unhandled exception"));
            report_line(out, format_args!("  #0  module+0x10"));
        });
        // the header and the two lines
        assert_eq!(lines.get(), 3);
    }

    #[test]
    fn closed_stderr_pipe_preserves_report_lines() {
        let (reader, mut broken) = std::io::pipe().unwrap();
        drop(reader);
        assert!(broken.write_all(b"probe").is_err());

        let long = "x".repeat(1200);
        let mut text = Vec::new();
        report_to_sinks(Some(&mut text), &mut broken, |out| {
            report_line(out, format_args!("larp: unhandled exception"));
            report_line(out, format_args!("  title said: {long}"));
        });
        let text = String::from_utf8(text).unwrap();
        let wanted = format!("\nlarp: unhandled exception\n  title said: {long}\n\n");
        assert!(text.ends_with(&wanted), "{text}");
    }

    /// A module image as an MSVC throw describes it: `ThrowInfo` at +0x100,
    /// its catchable type array at +0x200, the types from +0x300 and their
    /// descriptors from +0x400 (64 bytes each). Each type: its decorated
    /// name and the displacement of that base in the thrown object.
    fn throw_image(types: &[(&str, i32)]) -> Vec<u8> {
        let mut image = vec![0u8; 0x1000];
        let mut put = |at: usize, v: u32| image[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(0x100 + 12, 0x200);
        put(0x200, types.len() as u32);
        for (i, &(_, mdisp)) in types.iter().enumerate() {
            let (kind, descriptor) = (0x300 + 0x20 * i, 0x400 + 0x40 * i);
            put(0x200 + 4 + 4 * i, kind as u32);
            put(kind + 4, descriptor as u32);
            put(kind + 8, mdisp as u32);
            put(kind + 12, u32::MAX); // pdisp -1: no virtual base
        }
        for (i, &(name, _)) in types.iter().enumerate() {
            let at = 0x400 + 0x40 * i + 16;
            image[at..at + name.len()].copy_from_slice(name.as_bytes());
        }
        image
    }

    fn parameters(image: &[u8], object: usize) -> [usize; 15] {
        let mut p = [0usize; 15];
        p[0] = CPP_MAGIC;
        p[1] = object;
        p[2] = image.as_ptr() as usize + 0x100;
        p[3] = image.as_ptr() as usize;
        p
    }

    #[test]
    fn thrown_integer_is_named_with_its_value() {
        let image = throw_image(&[(".J", 0)]);
        let value = 0x8007_000e_u32;
        let p = parameters(&image, &raw const value as usize);
        assert_eq!(thrown(&p).to_string(), ".J = 0x8007000e");
    }

    #[test]
    fn thrown_standard_exception_is_named_with_its_message() {
        let image = throw_image(&[(".?AVruntime_error@std@@", 0), (".?AVexception@std@@", 0)]);
        let object: [usize; 3] = [0, c"invalid value".as_ptr() as usize, 0];
        let p = parameters(&image, object.as_ptr() as usize);
        assert_eq!(thrown(&p).to_string(), ".?AVruntime_error@std@@: invalid value");
    }

    /// A class whose `std::exception` base is not its first (Boost's
    /// `wrapexcept<E>` has `clone_base` ahead of `E`): the message pointer
    /// follows the table pointer of that base, not of the object.
    #[test]
    fn thrown_standard_exception_is_read_at_its_base() {
        let image = throw_image(&[(".?AVwrapped@@", 0), (".?AVexception@std@@", 8)]);
        let object: [usize; 4] = [0, 0, c"late base".as_ptr() as usize, 0];
        let p = parameters(&image, object.as_ptr() as usize);
        assert_eq!(thrown(&p).to_string(), ".?AVwrapped@@: late base");
    }

    #[test]
    fn negative_or_wrapping_base_displacements_are_checked() {
        let image = throw_image(&[(".?AVwrapped@@", 0), (".?AVexception@std@@", -8)]);
        let object: [usize; 3] = [0, c"earlier base".as_ptr() as usize, 0];
        let p = parameters(&image, object.as_ptr() as usize + 8);
        assert_eq!(thrown(&p).to_string(), ".?AVwrapped@@: earlier base");
        assert_eq!(thrown(&parameters(&image, 1)).to_string(), ".?AVwrapped@@");
    }

    /// A virtual `std::exception` base is found through the object's own
    /// tables, which the report does not walk.
    #[test]
    fn thrown_virtual_standard_exception_has_no_message() {
        let mut image = throw_image(&[(".?AVvirtual@@", 0), (".?AVexception@std@@", 0)]);
        image[0x320 + 12..0x320 + 16].copy_from_slice(&8u32.to_le_bytes()); // pdisp
        let object: [usize; 3] = [0, c"must not appear".as_ptr() as usize, 0];
        let p = parameters(&image, object.as_ptr() as usize);
        assert_eq!(thrown(&p).to_string(), ".?AVvirtual@@");
    }

    #[test]
    fn rethrows_and_invalid_throw_info_are_safe_to_report() {
        assert_eq!(thrown(&[CPP_MAGIC, 0, 0, 0]).to_string(), "rethrow");
        assert_eq!(thrown(&[CPP_MAGIC, 0, 1, 0]).to_string(), "unknown type");
        assert_eq!(thrown(&[CPP_MAGIC, 0, 1, 1]).to_string(), "unknown type");
        assert_eq!(thrown(&[CPP_MAGIC, 0, usize::MAX, 1]).to_string(), "unknown type");
        assert_eq!(thrown(&[]).to_string(), "unknown type");

        let mut image = throw_image(&[(".H", 0)]);
        let mut p = parameters(&image, 1);
        assert_eq!(thrown(&p).to_string(), ".H");
        p[3] = usize::MAX;
        assert_eq!(thrown(&p).to_string(), "unknown type");
        image[0x200..0x204].fill(0);
        assert_eq!(thrown(&parameters(&image, 0)).to_string(), "unknown type");
    }

    #[test]
    fn damaged_or_absent_objects_keep_the_exception_type() {
        let image = throw_image(&[(".?AVexception@std@@", 0)]);
        let object: [usize; 3] = [0, 1, 0];
        for address in [0, 1, usize::MAX, object.as_ptr() as usize] {
            assert_eq!(thrown(&parameters(&image, address)).to_string(), ".?AVexception@std@@");
        }
        let message = [b'x'; 1025];
        assert!(diagnostic_string(message.as_ptr() as usize).is_none());
    }

    #[test]
    fn diagnostic_reads_respect_the_last_accessible_byte() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE,
            VirtualAlloc, VirtualFree,
        };

        // SAFETY: reserve two pages, commit just the first, and initialize its last bytes.
        let pages = unsafe { VirtualAlloc(null_mut(), 8192, MEM_RESERVE, PAGE_NOACCESS) };
        assert!(!pages.is_null());
        // SAFETY: the first page is within the reservation.
        assert!(!unsafe { VirtualAlloc(pages, 4096, MEM_COMMIT, PAGE_READWRITE) }.is_null());
        let end = pages as usize + 4096;
        // SAFETY: the last four bytes of the committed page.
        unsafe { (pages.cast::<u8>().add(4092).cast::<[u8; 4]>()).write([b'x', 0, 0x0f, 0x01]) };
        assert_eq!(instruction_bytes(end - 2).to_string(), "0f 01");
        assert_eq!(instruction_bytes(end).to_string(), "unreadable");
        assert_eq!(diagnostic_string(end - 4).unwrap().bytes(), b"x");
        assert!(diagnostic_string(end - 2).is_none());
        assert!(diagnostic_bytes::<4>(end - 2).is_none());

        // The final word is readable but the next page is only reserved.
        // SAFETY: the last aligned word of the committed page.
        unsafe { pages.cast::<u64>().add(4096 / 8 - 1).write(0x2000) };
        assert_eq!(leaf_frames(end - 8, end - 8, end + 4096), [0x1000, 0x2000]);
        let slot = end - 0x188;
        let mut lines = Vec::new();
        report_tls(&raw const slot as usize, 0, |line| lines.push(line.to_string()));
        assert!(lines[0].ends_with(&format!(" 0x2000{}", " unreadable".repeat(9))));
        // SAFETY: release the entire reservation.
        assert_ne!(unsafe { VirtualFree(pages, 0, MEM_RELEASE) }, 0);
    }
}
