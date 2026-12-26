//! vcd: VCD (stdin) -> ASCII waveform YAML (stdout).
//! Rust port of vcd.c.  Build: cargo build --release   (Rust >= 1.78)
//! Usage: vcd < in.vcd > out.ascii
//! Env: LOW RAISE HIGH DROWN STX ETX SKIP (same as the C version)
//!
//! Only need core and alloc. The system access is in `sys`: raw syscalls (rustix, no libc)
//! on x86_64 Linux, std on the other systems.
#![cfg_attr(nolibc, no_std, no_main)]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use alloc::{format, vec};
use core::fmt::{self, Write};

const SFL: usize = 127; // scanf token limit
const ITV_TIME: usize = 10; // sample interval to display timestamp
const VALUES: &[u8] = b"0123456789zZxXbU-"; // allowed bus values/types

fn die(msg: impl fmt::Display) -> ! {
    let _ = writeln!(Err, "Fatal error. Send the VCD on https://github.com/yne/vcd/issues\nReason: {msg}");
    sys::exit(1)
}

/// unbuffered stderr
struct Err;
impl Write for Err {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        sys::eprint(s.as_bytes());
        Ok(())
    }
}

/// buffered stdout
struct Out(Vec<u8>);
impl Out {
    fn put(&mut self, b: &[u8]) {
        if self.0.len() + b.len() > self.0.capacity() {
            self.flush();
        }
        self.0.extend_from_slice(b);
    }
    fn flush(&mut self) {
        sys::print(&self.0);
        self.0.clear();
    }
}
impl Write for Out {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.put(s.as_bytes());
        Ok(())
    }
}

/* ---------- system: std ---------- */

#[cfg(not(nolibc))]
mod sys {
    use std::io::{stderr, stdin, stdout, ErrorKind, Read, Write};

    pub use std::process::exit;

    /// 0 at the end of the stream (or on error)
    pub fn read(buf: &mut [u8]) -> usize {
        loop {
            match stdin().lock().read(buf) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                r => return r.unwrap_or(0),
            }
        }
    }
    pub fn print(b: &[u8]) {
        let mut out = stdout().lock();
        if let Err(e) = out.write_all(b).and_then(|_| out.flush()) {
            exit((e.kind() != ErrorKind::BrokenPipe) as i32);
        }
    }
    pub fn eprint(b: &[u8]) {
        let _ = stderr().write_all(b);
    }
    pub fn env(key: &str) -> Option<String> {
        std::env::var_os(key).map(|v| v.to_string_lossy().into_owned())
    }
}
#[cfg(not(nolibc))]
fn main() {
    run();
}

/* ---------- system: raw syscalls ---------- */

#[cfg(nolibc)]
mod sys {
    use alloc::string::String;
    use core::alloc::{GlobalAlloc, Layout};
    use core::arch::{asm, global_asm};
    use core::cell::UnsafeCell;
    use core::ffi::c_void;
    use core::mem::size_of;
    use core::ptr::null_mut;
    use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};
    use rustix::fd::BorrowedFd;
    use rustix::io::Errno;
    use rustix::mm::{mmap_anonymous, mremap, munmap, MapFlags, MremapFlags, ProtFlags};
    use rustix::stdio;

    // SAFETY (stdio): nothing close them
    pub fn read(buf: &mut [u8]) -> usize {
        rustix::io::retry_on_intr(|| rustix::io::read(unsafe { stdio::stdin() }, &mut *buf)).unwrap_or(0)
    }
    pub fn print(b: &[u8]) {
        if let Err(e) = write_all(unsafe { stdio::stdout() }, b) {
            exit((e != Errno::PIPE) as i32);
        }
    }
    pub fn eprint(b: &[u8]) {
        let _ = write_all(unsafe { stdio::stderr() }, b);
    }
    fn write_all(fd: BorrowedFd, mut b: &[u8]) -> Result<(), Errno> {
        while !b.is_empty() {
            b = &b[rustix::io::retry_on_intr(|| rustix::io::write(fd, b))?..];
        }
        Ok(())
    }

    pub fn exit(code: i32) -> ! {
        // exit_group, not exposed by rustix
        unsafe { asm!("syscall", in("eax") 231, in("edi") code, options(noreturn, nostack)) }
    }

    // the kernel start the process with: argc, argv[argc], NULL, envp[], NULL
    global_asm!(".globl _start", "_start:", "xor ebp, ebp", "mov rdi, rsp", "call {}", "ud2", sym start);
    static ENVP: AtomicPtr<*const u8> = AtomicPtr::new(null_mut());

    unsafe extern "C" fn start(sp: *mut usize) -> ! {
        ENVP.store(sp.add(*sp + 2).cast(), Relaxed);
        crate::run();
        exit(0)
    }
    pub fn env(key: &str) -> Option<String> {
        let mut p = ENVP.load(Relaxed);
        loop {
            let var = unsafe { *p };
            if var.is_null() {
                return None;
            }
            let mut len = 0;
            // volatile: else it can be compiled to a strlen() call
            while unsafe { var.add(len).read_volatile() } != 0 {
                len += 1;
            }
            let var = unsafe { core::slice::from_raw_parts(var, len) };
            if let Some(v) = var.strip_prefix(key.as_bytes()).and_then(|v| v.strip_prefix(b"=")) {
                return Some(String::from_utf8_lossy(v).into_owned());
            }
            p = unsafe { p.add(1) };
        }
    }

    #[panic_handler]
    fn panic(info: &core::panic::PanicInfo) -> ! {
        crate::die(info)
    }

    /// Blocks of 2^n bytes, recycled by size. The big ones have their own mapping.
    struct Alloc(UnsafeCell<State>);
    struct State {
        free: [*mut u8; BIG.trailing_zeros() as usize], // [n] = last freed block of 2^n bytes
        chunk: *mut u8,                                 // where new small blocks are taken
        left: usize,
    }
    const BIG: usize = 1 << 16;
    const CHUNK: usize = 1 << 20;
    const PAGE: usize = 1 << 12;

    #[global_allocator]
    static ALLOC: Alloc = Alloc(UnsafeCell::new(State { free: [null_mut(); 16], chunk: null_mut(), left: 0 }));
    unsafe impl Sync for Alloc {} // there is only one thread

    fn block_size(l: Layout) -> usize {
        l.size().max(l.align()).max(16).next_power_of_two()
    }
    unsafe fn map(size: usize) -> *mut u8 {
        let prot = ProtFlags::READ | ProtFlags::WRITE;
        mmap_anonymous(null_mut(), size, prot, MapFlags::PRIVATE).map_or(null_mut(), |p| p.cast())
    }
    unsafe impl GlobalAlloc for Alloc {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            let size = block_size(l);
            if l.align() > PAGE {
                return null_mut();
            }
            if size >= BIG {
                return map(size);
            }
            let s = &mut *self.0.get();
            let free = &mut s.free[size.trailing_zeros() as usize];
            if !free.is_null() {
                let p = *free;
                *free = *p.cast(); // a free block start with the address of the next one
                return p;
            }
            let pad = s.chunk.align_offset(l.align().max(16));
            if s.left < pad + size {
                let chunk = map(CHUNK);
                if chunk.is_null() {
                    return chunk;
                }
                s.chunk = chunk.add(size);
                s.left = CHUNK - size;
                return chunk;
            }
            let p = s.chunk.add(pad);
            s.chunk = p.add(size);
            s.left -= pad + size;
            p
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            let size = block_size(l);
            if size >= BIG {
                let _ = munmap(p.cast(), size);
                return;
            }
            let free = &mut (*self.0.get()).free[size.trailing_zeros() as usize];
            *p.cast() = *free;
            *free = p;
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new_size: usize) -> *mut u8 {
            let new_l = Layout::from_size_align_unchecked(new_size, l.align());
            let (old, new) = (block_size(l), block_size(new_l));
            if old == new {
                return p;
            }
            if old >= BIG && new >= BIG {
                return mremap(p.cast(), old, new, MremapFlags::MAYMOVE).map_or(null_mut(), |p| p.cast());
            }
            let q = self.alloc(new_l);
            if !q.is_null() {
                q.copy_from_nonoverlapping(p, l.size().min(new_size));
                self.dealloc(p, l);
            }
            q
        }
    }

    // referenced by the prebuilt alloc crate, but never called: panic() exit without unwinding
    #[no_mangle]
    extern "C" fn rust_eh_personality() {}
    #[no_mangle]
    extern "C" fn _Unwind_Resume() -> ! {
        exit(1)
    }

    // the compiler generate calls to these libc functions
    #[no_mangle]
    unsafe extern "C" fn memcpy(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void {
        // "rep movsb" is slow to start: copy the small sizes with 2 (overlapping) moves
        macro_rules! copy2 {
            ($t:ty) => {{
                let (d, s, last) = (d.cast::<u8>(), s.cast::<u8>(), n - size_of::<$t>());
                let (x, y) = (s.cast::<$t>().read_unaligned(), s.add(last).cast::<$t>().read_unaligned());
                d.cast::<$t>().write_unaligned(x);
                d.add(last).cast::<$t>().write_unaligned(y);
                return d.cast();
            }};
        }
        match n {
            0 => return d,
            1 => copy2!(u8),
            2..=3 => copy2!(u16),
            4..=7 => copy2!(u32),
            8..=16 => copy2!(u64),
            _ => {}
        }
        asm!("rep movsb", inout("rcx") n => _, inout("rdi") d => _, inout("rsi") s => _, options(nostack, preserves_flags));
        d
    }
    #[no_mangle]
    unsafe extern "C" fn memmove(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void {
        if (d as usize).wrapping_sub(s as usize) >= n {
            return memcpy(d, s, n);
        }
        // d overlap the end of s: copy backward
        let (d_last, s_last) = (d.wrapping_add(n).wrapping_sub(1), s.wrapping_add(n).wrapping_sub(1));
        asm!("std", "rep movsb", "cld", inout("rcx") n => _, inout("rdi") d_last => _, inout("rsi") s_last => _, options(nostack));
        d
    }
    #[no_mangle]
    unsafe extern "C" fn memset(d: *mut c_void, c: i32, n: usize) -> *mut c_void {
        asm!("rep stosb", inout("rcx") n => _, inout("rdi") d => _, in("al") c as u8, options(nostack, preserves_flags));
        d
    }
    #[no_mangle]
    unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
        let (a, b): (*const u8, *const u8) = (a.cast(), b.cast());
        for i in 0..n {
            let (x, y) = (*a.add(i), *b.add(i));
            if x != y {
                return x as i32 - y as i32;
            }
        }
        0
    }
    #[no_mangle]
    unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
        memcmp(a, b, n)
    }
}

/* ---------- helpers ---------- */

// C isspace() in the "C" locale (note: u8::is_ascii_whitespace misses \v)
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | 0x09..=0x0d)
}

fn atoi(s: &[u8]) -> i64 {
    let mut i = 0;
    while i < s.len() && is_space(s[i]) {
        i += 1;
    }
    let mut neg = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        neg = s[i] == b'-';
        i += 1;
    }
    let mut n: i64 = 0;
    while i < s.len() && s[i].is_ascii_digit() {
        n = n.saturating_mul(10).saturating_add((s[i] - b'0') as i64);
        i += 1;
    }
    if neg { -n } else { n }
}

/// number of UTF-8 code points
fn unilen(s: &[u8]) -> usize {
    s.iter().filter(|&&b| b & 0xC0 != 0x80).count()
}

/// convert a base-94 (!...~) or 's'+num (ROHD) channel id to integer
fn chan_id(id: &[u8], is_str: bool) -> u64 {
    if is_str {
        atoi(&id[1..]) as u64
    } else {
        if id.len() > 9 {
            die(format_args!("channel ID too long: {}", String::from_utf8_lossy(id))); // > 64bit
        }
        // last char is the most significant digit, +1: '!' differs from '!!'
        id.iter().rev().fold(0u64, |acc, &b| {
            acc.wrapping_mul(94).wrapping_add((b as i8 as i64 - 33 + 1) as u64)
        })
    }
}

/* ---------- buffered byte input with scanf-like helpers ---------- */

struct Input {
    buf: Vec<u8>,
    pos: usize,
    len: usize,
}

impl Input {
    fn new() -> Self {
        Input { buf: vec![0u8; 1 << 16], pos: 0, len: 0 }
    }
    fn peek(&mut self) -> Option<u8> {
        if self.pos == self.len {
            self.pos = 0;
            self.len = sys::read(&mut self.buf);
        }
        if self.pos < self.len {
            Some(self.buf[self.pos])
        } else {
            None
        }
    }
    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }
    fn skip_ws(&mut self) {
        self.skip_while(is_space);
    }
    fn skip_while(&mut self, pred: impl Fn(u8) -> bool) {
        while let Some(b) = self.peek() {
            if !pred(b) {
                break;
            }
            self.pos += 1;
        }
    }
    /// scanf("%<max>[...]"): take up to `max` bytes matching `pred` (no leading-ws skip)
    fn take_while(&mut self, max: usize, pred: impl Fn(u8) -> bool) -> Vec<u8> {
        let mut v = Vec::new();
        while v.len() < max {
            match self.peek() {
                Some(b) if pred(b) => {
                    v.push(b);
                    self.pos += 1;
                }
                _ => break,
            }
        }
        v
    }
    /// scanf("%127s")
    fn token(&mut self) -> Vec<u8> {
        self.skip_ws();
        self.take_while(SFL, |b| !is_space(b))
    }
    /// scanf("%u")
    fn scan_u32(&mut self) -> Option<u32> {
        self.skip_ws();
        let neg = match self.peek() {
            Some(b'-') => {
                self.pos += 1;
                true
            }
            Some(b'+') => {
                self.pos += 1;
                false
            }
            _ => false,
        };
        let mut n: u64 = 0;
        let mut any = false;
        while let Some(b) = self.peek() {
            if !b.is_ascii_digit() {
                break;
            }
            n = n.saturating_mul(10).saturating_add((b - b'0') as u64);
            self.pos += 1;
            any = true;
        }
        if !any {
            return None;
        }
        Some((if neg { n.wrapping_neg() } else { n }) as u32)
    }
    /// scanf("%f") (decimal forms only)
    fn scan_f32(&mut self) -> Option<f32> {
        self.skip_ws();
        let mut s = String::new();
        if let Some(b @ (b'+' | b'-')) = self.peek() {
            s.push(b as char);
            self.pos += 1;
        }
        let mut digits = 0;
        while let Some(b) = self.peek().filter(u8::is_ascii_digit) {
            s.push(b as char);
            self.pos += 1;
            digits += 1;
        }
        if self.peek() == Some(b'.') {
            s.push('.');
            self.pos += 1;
            while let Some(b) = self.peek().filter(u8::is_ascii_digit) {
                s.push(b as char);
                self.pos += 1;
                digits += 1;
            }
        }
        if digits == 0 {
            return None;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let mut e = String::from("e");
            self.pos += 1;
            if let Some(b @ (b'+' | b'-')) = self.peek() {
                e.push(b as char);
                self.pos += 1;
            }
            let mut ed = 0;
            while let Some(b) = self.peek().filter(u8::is_ascii_digit) {
                e.push(b as char);
                self.pos += 1;
                ed += 1;
            }
            if ed > 0 {
                s.push_str(&e);
            }
        }
        s.parse::<f32>().ok()
    }
}

/* ---------- data model ---------- */

#[derive(Clone, Copy, Default)]
struct Sample {
    // 'UZX-...' => show state ; 0 => show val
    state: u8,
    val: u32,
}

struct Scope {
    parent: usize, // position in `scopes`, the default scope is its own parent
    group: usize,  // print order (same path => same group)
    path: Vec<u8>, // parent.child
}

struct Channel {
    id: u64,
    size: u32,
    scope: usize, // position in `scopes`
    name: Vec<u8>, // kept raw, trailing space included (like the C version)
    samples: Vec<Sample>,
}

struct Vcd {
    channels: Vec<Channel>, // dense storage, only declared channels
    index: BTreeMap<u64, usize>, // channel id -> position in `channels`
    scopes: Vec<Scope>,     // [0] = default
    groups: BTreeMap<Vec<u8>, usize>, // scope path -> group
    scope_cur: usize,
    total: usize,
    chan_str: bool,
    scale: f32,
    date: Vec<u8>,
    version: Vec<u8>,
    unit: Vec<u8>,
    ch_lim: usize,
    sz_lim: u32,
}

impl Vcd {
    fn new() -> Self {
        let mut vcd = Vcd {
            channels: Vec::new(),
            index: BTreeMap::new(),
            scopes: Vec::new(),
            groups: BTreeMap::new(),
            scope_cur: 0,
            total: 0,
            chan_str: false,
            scale: 0.0,
            date: Vec::new(),
            version: Vec::new(),
            unit: Vec::new(),
            ch_lim: 0,
            sz_lim: 0,
        };
        vcd.enter_scope(b"default");
        vcd
    }

    /// enter a scope nested in the current one
    fn enter_scope(&mut self, name: &[u8]) {
        let parent = self.scope_cur;
        let mut path = Vec::new();
        // the default scope isn't part of the path
        if parent != 0 && !self.scopes[parent].path.is_empty() {
            path.extend_from_slice(&self.scopes[parent].path);
            path.push(b'.');
        }
        path.extend_from_slice(name);
        let new_group = self.groups.len();
        let group = *self.groups.entry(path.clone()).or_insert(new_group);
        self.scope_cur = self.scopes.len();
        self.scopes.push(Scope { parent, group, path });
    }

    /// read a $instruction and its opts if needed
    fn instruction(&mut self, inp: &mut Input) {
        let token = inp.token();
        match token.as_slice() {
            b"var" => {
                inp.skip_ws();
                inp.skip_while(|b| !is_space(b)); // var type (wire, reg, ...)
                let Some(size) = inp.scan_u32() else { die("malformed $var: missing size") };
                inp.skip_ws();
                let id = inp.take_while(SFL, |b| b != b' ');
                inp.skip_ws();
                let name = inp.take_while(SFL, |b| b != b'$');
                if id.is_empty() {
                    die("malformed $var: missing channel id");
                }
                self.ch_lim = self.ch_lim.max(name.len());
                self.sz_lim = self.sz_lim.max(size);
                let key = chan_id(&id, self.chan_str);
                let ch = Channel {
                    id: key,
                    size,
                    scope: self.scope_cur,
                    name,
                    samples: vec![Sample::default()],
                };
                match self.index.get(&key) {
                    Some(&i) => self.channels[i] = ch,
                    None => {
                        self.index.insert(key, self.channels.len());
                        self.channels.push(ch);
                    }
                }
            }
            b"scope" => {
                inp.skip_ws();
                inp.skip_while(|b| !is_space(b)); // scope type (module, ...)
                inp.skip_ws();
                let name = inp.take_while(SFL, |b| b != b' ' && b != b'$');
                self.enter_scope(&name);
            }
            b"date" => {
                inp.skip_ws();
                let v = inp.take_while(SFL, |b| b != b'$' && b != b'\n');
                if !v.is_empty() {
                    self.date = v;
                }
            }
            b"version" => {
                inp.skip_ws();
                let v = inp.take_while(SFL, |b| b != b'$' && b != b'\n');
                if !v.is_empty() {
                    self.version = v;
                }
                // ROHD use 's'+digit channel ID sequencing
                self.chan_str = self.version.windows(4).any(|w| w == b"ROHD");
            }
            b"timescale" => {
                inp.skip_ws();
                if let Some(f) = inp.scan_f32() {
                    self.scale = f;
                    let u = inp.take_while(SFL, |b| b != b'$' && b != b'\n');
                    if !u.is_empty() {
                        self.unit = u;
                    }
                }
            }
            b"comment" | b"enddefinitions" => {
                inp.skip_ws();
                inp.skip_while(|b| b != b'$');
            }
            b"upscope" => {
                inp.skip_ws();
                inp.skip_while(|b| b != b'$');
                self.scope_cur = self.scopes[self.scope_cur].parent;
            }
            b"dumpvars" | b"end" => {}
            _ => {
                sys::print(b"unknown token : ");
                sys::print(&token);
                sys::print(b"\n");
            }
        }
    }

    /// Parse a time line (ex: '#210000000') and copy all previous samples values
    fn timestamp(&mut self, inp: &mut Input) {
        let t = self.total;
        if t > 0 {
            for ch in self.channels.iter_mut().filter(|c| c.size != 0) {
                let last = ch.samples.get(t - 1).or(ch.samples.last()).copied().unwrap_or_default();
                ch.samples.resize(t + 1, last);
            }
        }
        let _ = inp.scan_u32(); // the timestamp value itself is not stored
        self.total += 1;
    }

    /// sample line ends with the channel ID and starts either with a state or data:
    /// 1^ | Z^ | b0100 ^ | 0! 0" 1#
    fn sample(&mut self, inp: &mut Input, c: u8) {
        let mut s = Sample::default();
        if c == b'b' {
            while let Some(c) = inp.bump() {
                if c == b' ' {
                    break;
                }
                if c == b'0' || c == b'1' {
                    s.val = s.val.wrapping_mul(2).wrapping_add((c - b'0') as u32);
                } else if VALUES.contains(&c) {
                    s.state = c;
                } else {
                    die(format_args!("Unknown sample value: {}", c as char));
                }
            }
        } else {
            if c.is_ascii_alphabetic() {
                s.state = c;
            }
            if c.is_ascii_digit() {
                s.val = (c - b'0') as u32;
            }
        }
        let id = inp.take_while(SFL, |b| b != b' ' && b != b'\n');
        if self.total == 0 {
            return; // ROHD define value BEFORE timestamp #0
        }
        if id.is_empty() {
            die("sample without channel id");
        }
        let Some(&i) = self.index.get(&chan_id(&id, self.chan_str)) else {
            die(format_args!("sample for undeclared channel id: {}", String::from_utf8_lossy(&id)));
        };
        let ch = &mut self.channels[i];
        let idx = self.total - 1;
        if idx >= ch.samples.len() {
            ch.samples.resize(idx + 1, Sample::default());
        }
        ch.samples[idx] = s;
    }

    fn parse(&mut self, inp: &mut Input) {
        while let Some(c) = inp.bump() {
            if is_space(c) {
                continue;
            }
            if c == b'$' {
                self.instruction(inp);
            } else if c == b'#' {
                self.timestamp(inp);
            } else if VALUES.contains(&c) {
                self.sample(inp, c);
            } else {
                die(format_args!("unknow char : {}", c as char));
            }
        }
    }
}

/* ---------- output ---------- */

struct PrintOpt {
    low: Vec<u8>,
    raise: Vec<u8>,
    high: Vec<u8>,
    drown: Vec<u8>,
    start: Vec<u8>,
    end: Vec<u8>,
    skip: u32,
}

/// printf("%-*s", width, bytes) (width counted in bytes, like C)
fn left(out: &mut Out, b: &[u8], width: usize) {
    out.put(b);
    for _ in b.len()..width {
        out.put(b" ");
    }
}

fn trim_zeros(s: &str) -> &str {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s
    }
}

/// printf("%g", v)
fn fmt_g(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    if v.is_infinite() {
        return if v < 0.0 { "-inf" } else { "inf" }.into();
    }
    const P: i32 = 6;
    let e = format!("{:.*e}", (P - 1) as usize, v);
    let (mant, exp) = e.split_once('e').unwrap();
    let x: i32 = exp.parse().unwrap();
    if !(-4..P).contains(&x) {
        format!("{}e{}{:02}", trim_zeros(mant), if x < 0 { '-' } else { '+' }, x.abs())
    } else {
        trim_zeros(&format!("{:.*}", (P - 1 - x) as usize, v)).to_string()
    }
}

fn print_yml(v: &Vcd, opt: &PrintOpt, out: &mut Out) {
    if unilen(&opt.high) != 1 {
        die("high waveform length must be 1");
    }
    if unilen(&opt.low) != 1 {
        die("low waveform length must be 1");
    }
    if unilen(&opt.drown) > 1 {
        die("drown waveform length must be 1 or empty");
    }
    if unilen(&opt.raise) > 1 {
        die("raise waveform length must be 1 or empty");
    }

    let zoom = (v.sz_lim.wrapping_add(7) >> 2) as i32; // how many char per sample (8bit => 2)
    let z = zoom.max(0) as usize;
    let trans = !opt.drown.is_empty() && !opt.raise.is_empty();
    let total = v.total;
    let skip = opt.skip as usize;

    let _ = write!(out, "global:\n  zoom: {zoom}\n  date: ");
    out.put(&v.date);
    let _ = write!(
        out,
        "\n  total: {}\n  skip: {}\n  time:\n    scale: {:.2}\n    unit: ",
        total as i32, opt.skip as i32, v.scale as f64
    );
    out.put(&v.unit);
    out.put(b"\n    ");
    left(out, b"line", v.ch_lim);
    out.put(b": ");
    out.put(&opt.start);
    let w = (ITV_TIME as i32 * zoom - 1).unsigned_abs() as usize;
    let mut smpl = opt.skip as f64;
    while smpl < total as f64 {
        left(out, fmt_g(smpl * v.scale as f64).as_bytes(), w);
        out.put(b" ");
        smpl += ITV_TIME as f64;
    }
    out.put(&opt.end);
    out.put(b"\nchannels:\n");

    // output is grouped by scope, then ordered by channel id
    let mut order: Vec<usize> = (0..v.channels.len()).filter(|&i| v.channels[i].size != 0).collect();
    let group = |ch: &Channel| v.scopes[ch.scope].group;
    order.sort_by_key(|&i| (group(&v.channels[i]), v.channels[i].id));
    let mut last = None; // group of the last printed channel

    for i in order {
        let ch = &v.channels[i];
        // print scope (if changed)
        if last != Some(group(ch)) {
            out.put(b"  ");
            out.put(&v.scopes[ch.scope].path);
            out.put(b":\n");
        }
        last = Some(group(ch));

        out.put(b"    ");
        left(out, &ch.name, v.ch_lim);
        out.put(b": ");
        out.put(&opt.start);
        for i in skip..total {
            let s = ch.samples.get(i).copied().unwrap_or_default();
            let prev = ch.samples.get(i.saturating_sub(1)).copied().unwrap_or_default();
            if s.state != 0 {
                // state data: UUUUZZZZ-
                left(out, &[s.state], z);
            } else if ch.size == 1 {
                // binary wave: ▁▁╱▔▔
                for k in 0..z {
                    if k == 0 && trans && prev.state == 0 && s.val != prev.val {
                        out.put(if prev.val != 0 { opt.drown.as_slice() } else { opt.raise.as_slice() });
                    } else {
                        out.put(if s.val != 0 { opt.high.as_slice() } else { opt.low.as_slice() });
                    }
                }
            } else {
                // bus: show hex value
                let _ = write!(out, "{:<w$X}", s.val, w = z);
            }
        }
        out.put(&opt.end);
        out.put(b"\n");
    }
}

fn env_bytes(key: &str, default: &str) -> Vec<u8> {
    sys::env(key).unwrap_or_else(|| default.to_string()).into_bytes()
}

fn run() {
    let opt = PrintOpt {
        low: env_bytes("LOW", "▁"),
        raise: env_bytes("RAISE", "╱"),
        high: env_bytes("HIGH", "▔"),
        drown: env_bytes("DROWN", "╲"),
        start: env_bytes("STX", "\""),
        end: env_bytes("ETX", "\""),
        skip: atoi(&env_bytes("SKIP", "0")) as u32,
    };

    let mut vcd = Vcd::new();
    vcd.parse(&mut Input::new());

    let mut out = Out(Vec::with_capacity(1 << 16));
    print_yml(&vcd, &opt, &mut out);
    out.flush();
}
