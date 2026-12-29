#![feature(f16)]
//! Backend-agnostic functions a compiled Oi program calls at runtime.

use indexmap::{IndexMap, map::MutableKeys};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, c_char};
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher, Hash, Hasher};
use std::mem::{ManuallyDrop, size_of};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

// Flush stdout, then fail without a core dump.
fn die() -> ! {
	flush();
	std::process::exit(101);
}

macro_rules! fatal {
	($($t:tt)*) => {{
		eprintln!($($t)*);
		die()
	}};
}

// A `repr(i64)` enum the JIT passes across the ABI as a raw i64.
trait Decode: Copy {
	const COUNT: i64;
	const WHAT: &str;

	fn from_i64(v: i64) -> Self {
		if !(0..Self::COUNT).contains(&v) {
			fatal!("invalid {}: {v}", Self::WHAT);
		}
		unsafe { std::mem::transmute_copy(&v) }
	}
}

// Type tag shared with the compiler.
#[repr(i64)]
#[derive(Clone, Copy)]
pub enum Tag {
	Bool,
	Int,
	UInt,
	Float,
	Str,
	Raw,
	Key,
}

impl Decode for Tag {
	const COUNT: i64 = 7;
	const WHAT: &str = "tag";
}

// Output sink for writing.
#[repr(i64)]
#[derive(Clone, Copy)]
pub enum Sink {
	Out,
	Err,
	Buf,
}

impl Decode for Sink {
	const COUNT: i64 = 3;
	const WHAT: &str = "sink";
}

// What a trace descriptor slot holds.
#[repr(i64)]
#[derive(Clone, Copy, PartialEq)]
pub enum SlotKind {
	Ref,
	Struct,
	Array,
	Map,
	Str,
	Refs,  // `[]^T`, or `[]S` with its struct descriptor
	Elems, // an array that owns its elements
}

impl Decode for SlotKind {
	const COUNT: i64 = 7;
	const WHAT: &str = "slot";
}

// a TLS dtor would pin a `--lib` past `dlclose`
thread_local! {
	static BUF: ManuallyDrop<RefCell<Vec<u8>>> = const { ManuallyDrop::new(RefCell::new(Vec::new())) };
}

// Route a fragment to its sink.
fn emit(sink: i64, s: &[u8]) {
	use std::io::Write;
	match Sink::from_i64(sink) {
		Sink::Out => std::io::stdout().write_all(s),
		Sink::Err => std::io::stderr().write_all(s),
		Sink::Buf => Ok(BUF.with(|b| b.borrow_mut().extend_from_slice(s))),
	}
	.unwrap_or_else(|e| fatal!("write failed: {e}"))
}

// String header layout, counted on the header since strings are immutable.
// A view's `owner` holds its bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StrHeader {
	data: i64,
	len: i64,
	rc: i64,
	owner: *mut StrHeader,
}

/// Read a string handle's bytes, excluding the trailing NUL.
/// # Safety
/// `header` must point to a valid string header.
pub unsafe fn str_bytes<'a>(header: *const StrHeader) -> &'a [u8] {
	let StrHeader { data, len, .. } = unsafe { *header };
	unsafe { bytes(data, len) }
}

// Null-safe byte slice.
unsafe fn bytes<'a>(data: i64, len: i64) -> &'a [u8] {
	if data == 0 || len <= 0 {
		&[]
	} else {
		unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) }
	}
}

// A string handle's bytes.
unsafe fn str_lossy<'a>(header: *const StrHeader) -> std::borrow::Cow<'a, str> {
	String::from_utf8_lossy(unsafe { str_bytes(header) })
}

/// Allocate a fresh string handle owning a copy of `bytes` right after it, plus a trailing NUL for C interop.
pub fn str_new(a: *const Allocator, bytes: &[u8]) -> *const StrHeader {
	let len = bytes.len() as i64;
	unsafe {
		let out = str_header(a, len + 1, 0, len, std::ptr::null_mut());
		(*out).data = out.add(1) as i64;
		std::ptr::copy_nonoverlapping(bytes.as_ptr(), (*out).data as *mut u8, bytes.len());
		out
	}
}

// A counted string header with `extra` bytes of room after it.
unsafe fn str_header(a: *const Allocator, extra: i64, data: i64, len: i64, owner: *mut StrHeader) -> *mut StrHeader {
	let out = unsafe { alloc(a, size_of::<StrHeader>() as i64 + extra) } as *mut StrHeader;
	unsafe { *out = StrHeader { data, len, rc: 1, owner } };
	out
}

// Render one value to a string.
fn render(tag: Tag, bits: i64, width: i64) -> String {
	match tag {
		Tag::Bool => (bits == 1).to_string(),
		Tag::Int => bits.to_string(),
		Tag::UInt => (bits as u64).to_string(),
		Tag::Float => match width {
			16 => format!("{:?}", f16::from_bits(bits as u16)),
			32 => format!("{:?}", f32::from_bits(bits as u32)),
			_ => format!("{:?}", f64::from_bits(bits as u64)),
		},
		Tag::Str | Tag::Raw => format!("{:?}", unsafe { str_lossy(bits as *const StrHeader) }),
		Tag::Key => unreachable!("compound keys print through their own printer"),
	}
}

// Write a rendered value fragment.
#[unsafe(export_name = "oi_write")]
pub extern "C" fn write(tag: i64, bits: i64, width: i64, quote: i64, sink: i64) {
	match (Tag::from_i64(tag), quote != 0) {
		(Tag::Str, false) | (Tag::Raw, _) => emit(sink, unsafe { str_bytes(bits as *const StrHeader) }),
		(tag, _) => emit(sink, render(tag, bits, width).as_bytes()),
	}
}

#[unsafe(export_name = "oi_write_wide")]
pub extern "C" fn write_wide(n: i128, signed: i64, sink: i64) {
	let s = if signed != 0 {
		n.to_string()
	} else {
		(n as u128).to_string()
	};
	emit(sink, s.as_bytes());
}

// Handle ops cranelift doesn't do for us.
#[unsafe(export_name = "oi_div_wide")]
pub extern "C" fn div_wide(a: i128, b: i128, signed: i64, rem: i64) -> i128 {
	if b == 0 {
		fatal!("division by zero");
	}
	match (signed != 0, rem != 0) {
		(true, false) => a.checked_div(b).unwrap_or_else(|| fatal!("division overflow")),
		(true, true) => a.wrapping_rem(b),
		(false, false) => ((a as u128) / (b as u128)) as i128,
		(false, true) => ((a as u128) % (b as u128)) as i128,
	}
}

#[unsafe(export_name = "oi_wide_to_float")]
pub extern "C" fn wide_to_float(a: i128, signed: i64) -> f64 {
	if signed != 0 { a as f64 } else { a as u128 as f64 }
}

#[unsafe(export_name = "oi_float_to_wide")]
pub extern "C" fn float_to_wide(x: f64, signed: i64) -> i128 {
	if signed != 0 { x as i128 } else { x as u128 as i128 }
}

// Write the ", " separator before every element but the first.
#[unsafe(export_name = "oi_write_sep")]
pub extern "C" fn write_sep(i: i64, sink: i64) {
	if i > 0 {
		emit(sink, b", ");
	}
}

/// Panic with an out-of-bounds message.
/// # Safety
/// `ctx` must be null or point to a valid `Context` record, and `at` must be a valid handle.
#[unsafe(export_name = "oi_panic_oob")]
pub unsafe extern "C" fn panic_oob(ctx: *const i64, index: i64, len: i64, at: *const i64) -> ! {
	let text = format!("index out of range: the length is {len} but the index is {index}");
	// borrowed, not allocated
	let msg = StrHeader {
		data: text.as_ptr() as i64,
		len: text.len() as i64,
		rc: IMMORTAL,
		owner: std::ptr::null_mut(),
	};
	unsafe { abort_with(ctx, at, "", &msg) }
}

// Saturate integer exponents.
#[unsafe(export_name = "oi_pow_sat")]
pub extern "C" fn pow_sat(base: i128, exp: i128) -> i128 {
	if exp < 0 {
		fatal!("negative exponent: {exp}");
	}
	// past 128 bits only the exponent's parity matters
	base.saturating_pow(exp.min(i128::BITS as i128 + exp % 2) as u32)
}

#[unsafe(export_name = "oi_pow_wide")]
pub extern "C" fn pow_wide(base: i128, exp: i64) -> i128 {
	if exp < 0 {
		fatal!("negative exponent: {exp}");
	}
	base.wrapping_pow(exp as u32)
}

// Whether a 128-bit `*` or `**` overflows.
#[unsafe(export_name = "oi_overflows_wide")]
pub extern "C" fn overflows_wide(a: i128, b: i128, signed: i64, pow: i64) -> i64 {
	let exp = u32::try_from(b).unwrap_or(u32::MAX);
	(match (signed != 0, pow != 0) {
		(true, false) => a.checked_mul(b).is_none(),
		(false, false) => (a as u128).checked_mul(b as u128).is_none(),
		(true, true) => a.checked_pow(exp).is_none(),
		(false, true) => (a as u128).checked_pow(exp).is_none(),
	}) as i64
}

#[unsafe(export_name = "oi_f16_to_f32")]
pub extern "C" fn f16_to_f32(bits: u16) -> f32 {
	f16::from_bits(bits) as f32
}

#[unsafe(export_name = "oi_f32_to_f16")]
pub extern "C" fn f32_to_f16(x: f32) -> u16 {
	(x as f16).to_bits()
}

#[unsafe(export_name = "oi_pow_float")]
pub extern "C" fn pow_float(base: f64, exp: f64) -> f64 {
	base.powf(exp)
}

// Print `{prefix}{msg}` and abort.
unsafe fn abort_with(ctx: *const i64, at: *const i64, prefix: &str, msg: *const StrHeader) -> ! {
	let obj = if ctx.is_null() { 0 } else { unsafe { *ctx.add(3) } };
	if obj != 0 {
		let hook: extern "C" fn(i64, i64, i64, i64) = unsafe { std::mem::transmute(*(obj as *const i64)) };
		hook(msg as i64, at as i64, ctx as i64, obj);
	}
	let msg = unsafe { str_lossy(msg) };
	fatal!("{prefix}{msg}");
}

/// Print an assertion failure message and abort.
/// # Safety
/// `ctx` must be null or a valid `Context` record, and `msg` and `at` must be valid handles.
#[unsafe(export_name = "oi_assert_fail")]
pub unsafe extern "C" fn assert_fail(ctx: *const i64, msg: *const StrHeader, at: *const i64) {
	unsafe { abort_with(ctx, at, "assertion failed: ", msg) }
}

/// Print a panic message and abort.
/// # Safety
/// `ctx` must be null or a valid `Context` record, and `msg` and `at` must be valid handles.
#[unsafe(export_name = "oi_panic")]
pub unsafe extern "C" fn panic(ctx: *const i64, msg: *const StrHeader, at: *const i64) {
	unsafe { abort_with(ctx, at, "panic: ", msg) }
}

/// Report main's error and exit 1.
/// # Safety
/// `msg` must be a valid string handle.
#[unsafe(export_name = "oi_fail")]
pub unsafe extern "C" fn fail(msg: *const StrHeader) {
	eprintln!("error: {}", unsafe { str_lossy(msg) });
	flush();
	std::process::exit(1);
}

/// Flush buffered stdout.
#[unsafe(export_name = "oi_flush")]
pub extern "C" fn flush() {
	let _ = std::io::Write::flush(&mut std::io::stdout());
}

/// Copy a c-string's bytes into a fresh string handle.
/// # Safety
/// `header` must point to a valid array header.
#[unsafe(export_name = "oi_str_from_bytes")]
pub unsafe extern "C" fn str_from_bytes(a: *const Allocator, header: *const Header) -> *const StrHeader {
	let Header { data, len, .. } = unsafe { *header };
	str_new(a, unsafe { bytes(data, len) })
}

/// Compare two string handles.
/// # Safety
/// `a` and `b` must be valid string handles.
#[unsafe(export_name = "oi_str_eq")]
pub unsafe extern "C" fn str_eq(a: *const StrHeader, b: *const StrHeader) -> i64 {
	let a = unsafe { str_bytes(a) };
	let b = unsafe { str_bytes(b) };
	(a == b) as i64
}

/// Hash a string's bytes.
/// # Safety
/// `s` must be a valid string handle.
#[unsafe(export_name = "oi_str_hash")]
pub unsafe extern "C" fn str_hash(s: *const StrHeader) -> i64 {
	BuildHasherDefault::<DefaultHasher>::default().hash_one(unsafe { str_bytes(s) }) as i64
}

/// Order two string handles by byte, as -1, 0 or 1.
/// # Safety
/// `a` and `b` must be valid string handles.
#[unsafe(export_name = "oi_str_cmp")]
pub unsafe extern "C" fn str_cmp(a: *const StrHeader, b: *const StrHeader) -> i64 {
	unsafe { str_bytes(a).cmp(str_bytes(b)) as i64 }
}

/// Concatenate two string handles into a fresh one.
/// # Safety
/// `a` and `b` must be valid string handles.
#[unsafe(export_name = "oi_str_concat")]
pub unsafe extern "C" fn str_concat(
	alloc: *const Allocator,
	a: *const StrHeader,
	b: *const StrHeader,
) -> *const StrHeader {
	let a = unsafe { str_bytes(a) };
	let b = unsafe { str_bytes(b) };
	let mut out = Vec::with_capacity(a.len() + b.len());
	out.extend_from_slice(a);
	out.extend_from_slice(b);
	str_new(alloc, &out)
}

/// Append `b` to `a` for `a += b`.
/// In place when only `a` has room, and otherwise into a copy.
/// # Safety
/// `a` and `b` must be valid string handles.
#[unsafe(export_name = "oi_str_append")]
pub unsafe extern "C" fn str_append(
	alloc: *const Allocator,
	a: *mut StrHeader,
	b: *const StrHeader,
) -> *const StrHeader {
	let (head, tail) = unsafe { (str_bytes(a), str_bytes(b)) };
	let len = (head.len() + tail.len()) as i64;
	unsafe {
		// bounded by alloc prefix of owner
		let owned = (*a).rc == 1 && (*a).owner.is_null();
		let out = if owned && len < *(a as *const i64).byte_sub(PREFIX) - (PREFIX + size_of::<StrHeader>()) as i64 {
			(*a).rc = 2;
			a
		} else {
			let out = str_header(alloc, len * 2 + 1, 0, 0, std::ptr::null_mut());
			(*out).data = out.add(1) as i64;
			std::ptr::copy_nonoverlapping(head.as_ptr(), (*out).data as *mut u8, head.len());
			out
		};
		std::ptr::copy_nonoverlapping(tail.as_ptr(), ((*out).data as *mut u8).add(head.len()), tail.len());
		(*out).len = len;
		out
	}
}

/// NUL-terminated pointer to the string's bytes.
/// For owned strings (already NUL-terminated) this is the buffer as-is, and for views it's a fresh leaked copy.
/// # Safety
/// `header` must point to a valid string header.
#[unsafe(export_name = "oi_str_cstr")]
pub unsafe extern "C" fn str_cstr(header: *const StrHeader) -> i64 {
	let StrHeader { data, len, .. } = unsafe { *header };
	if data != 0 && unsafe { *((data + len) as *const u8) } == 0 {
		return data;
	}
	let mut buf = unsafe { str_bytes(header) }.to_vec();
	buf.push(0);
	Box::leak(buf.into_boxed_slice()).as_ptr() as i64
}

/// Build a string handle by copying a NUL-terminated C string's bytes.
/// # Safety
/// `ptr` must be null or point to a valid NUL-terminated C string.
#[unsafe(export_name = "oi_cstr_str")]
pub unsafe extern "C" fn cstr_str(a: *const Allocator, ptr: i64) -> *const StrHeader {
	if ptr == 0 {
		return str_new(a, &[]);
	}
	let bytes = unsafe { std::ffi::CStr::from_ptr(ptr as *const std::ffi::c_char) }.to_bytes();
	str_new(a, bytes)
}

/// Build a string handle by copying `len` bytes from `data`.
/// # Safety
/// `data` must be null or point to at least `len` readable bytes.
#[unsafe(export_name = "oi_ptr_string")]
pub unsafe extern "C" fn ptr_string(a: *const Allocator, data: i64, len: i64) -> *const StrHeader {
	str_new(a, unsafe { bytes(data, len) })
}

/// Copy bytes from `data` into a fresh rc'd array buffer.
/// # Safety
/// `data` must be null or point to at least `bytes` readable bytes.
#[unsafe(export_name = "oi_ptr_buffer")]
pub unsafe extern "C" fn ptr_buffer(a: *const Allocator, data: i64, bytes: i64) -> i64 {
	let bytes = if data == 0 { 0 } else { bytes.max(0) };
	let buf = unsafe { buffer_alloc(a, bytes) };
	if bytes > 0 {
		unsafe { std::ptr::copy_nonoverlapping(data as *const u8, buf, bytes as usize) };
	}
	buf as i64
}

// Resolve a trait object's field address.
#[unsafe(export_name = "oi_trait_field")]
pub extern "C" fn trait_field(data: i64, off: i64) -> i64 {
	if off & 2 != 0 {
		return off & !2;
	}
	match off & 1 {
		0 => data + off,
		_ => unsafe { *((data + (off & 0xFFFF_FFFE)) as *const i64) + (off >> 32) },
	}
}

// Opaque to the optimizer.
#[unsafe(export_name = "oi_black_box")]
pub extern "C" fn black_box(_: *mut u8) {}

// Current buffer length.
#[unsafe(export_name = "oi_str_mark")]
pub extern "C" fn str_mark() -> i64 {
	BUF.with(|b| b.borrow().len() as i64)
}

// Split the buffer tail from `mark` into a fresh string handle.
#[unsafe(export_name = "oi_str_take")]
pub extern "C" fn str_take(a: *const Allocator, mark: i64) -> *const StrHeader {
	BUF.with(|b| str_new(a, &b.borrow_mut().split_off(mark as usize)))
}

// Active managed allocations by address.
pub static LIVE: Mutex<BTreeMap<usize, Option<&str>>> = Mutex::new(BTreeMap::new());

type AllocProc = unsafe extern "C" fn(*mut u8, i64, i64, i64, *mut u8, i64) -> *mut u8;

/// `core.Alloc`, a C-callable proc plus the state it owns.
#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
pub struct Allocator {
	proc: i64,
	data: i64,
}

// `proc` modes, shared with core/context.oi.
const ALLOC: i64 = 0;
const FREE: i64 = 1;

// `alloc` prefixes each block with its size and a copy of its allocator, so `free` outlives both ctx and record.
const PREFIX: usize = 24;

fn layout(size: i64) -> std::alloc::Layout {
	std::alloc::Layout::from_size_align(size.max(1) as usize, 8).unwrap()
}

fn record(proc: AllocProc, data: i64) -> *const Allocator {
	Box::leak(Box::new(Allocator { proc: proc as i64, data }))
}

/// The system heap, and what the root context allocates from.
#[unsafe(export_name = "oi_system_allocator")]
pub extern "C" fn system_allocator() -> *const Allocator {
	static SYSTEM: OnceLock<usize> = OnceLock::new();
	*SYSTEM.get_or_init(|| record(sys_proc, 0) as usize) as *const Allocator
}

/// The system heap, untracked by LIVE, for the root context's defaults.
#[unsafe(export_name = "oi_root_allocator")]
pub extern "C" fn root_allocator() -> *const Allocator {
	static ROOT: OnceLock<usize> = OnceLock::new();
	*ROOT.get_or_init(|| record(sys_proc, 1) as usize) as *const Allocator
}

unsafe extern "C" fn sys_proc(_: *mut u8, mode: i64, size: i64, _: i64, old: *mut u8, old_size: i64) -> *mut u8 {
	match mode {
		ALLOC => unsafe { std::alloc::alloc_zeroed(layout(size)) },
		FREE => unsafe {
			std::alloc::dealloc(old, layout(old_size));
			std::ptr::null_mut()
		},
		_ => std::ptr::null_mut(),
	}
}

/// Drive an allocator's proc.
/// Procs zero what they hand back and return null only on failure.
unsafe fn call_proc(a: *const Allocator, mode: i64, size: i64, old: *mut u8, old_size: i64) -> *mut u8 {
	let p: AllocProc = unsafe { std::mem::transmute((*a).proc) };
	let out = unsafe { p((*a).data as *mut u8, mode, size, 8, old, old_size) };
	if mode == ALLOC && out.is_null() {
		fatal!("allocator returned null for {size} bytes");
	}
	out
}

/// Bytes straight from the given allocator, with no `alloc` prefix.
unsafe fn raw_alloc(a: *const Allocator, size: i64) -> *mut u8 {
	unsafe { call_proc(a, ALLOC, size, std::ptr::null_mut(), 0) }
}

/// Allocate `size` zeroed bytes for a composite value (e.g. a tuple's field slots).
/// # Safety
/// `a` must point to a valid allocator record.
#[unsafe(export_name = "oi_alloc")]
pub unsafe extern "C" fn alloc(a: *const Allocator, size: i64) -> *mut u8 {
	let size = size.max(1) + PREFIX as i64;

	unsafe {
		let base = raw_alloc(a, size);
		*(base as *mut i64) = size;
		*(base.add(8) as *mut Allocator) = *a;

		let out = base.add(PREFIX);
		if leak_check() != 0 && *a != *root_allocator() {
			LIVE.lock().unwrap().insert(out as usize, None);
		}

		out
	}
}

/// Allocate an rc box of `size` bytes after its descriptor and count.
/// # Safety
/// `a` must point to a valid allocator record and `desc` be null or a trace descriptor.
#[unsafe(export_name = "oi_box_alloc")]
pub unsafe extern "C" fn box_alloc(a: *const Allocator, size: i64, desc: *const i64) -> *mut u8 {
	unsafe {
		let base = alloc(a, size + 16);
		*(base as *mut [i64; 2]) = [desc as i64, 1];

		if leak_check() != 0 && !desc.is_null() {
			let name = CStr::from_ptr(*desc.add(4) as _).to_str().ok();
			LIVE.lock().unwrap().entry(base as usize).and_modify(|live| *live = name);
		}

		base.add(16)
	}
}

/// Free an `alloc` result through the allocator in its prefix.
/// # Safety
/// `ptr` must be null or a live `alloc` result.
#[unsafe(export_name = "oi_free")]
pub unsafe extern "C" fn free(ptr: *mut u8) {
	if ptr.is_null() {
		return;
	}
	unsafe {
		if leak_check() != 0 {
			LIVE.lock().unwrap().remove(&(ptr as usize));
		}

		let base = ptr.sub(PREFIX);
		call_proc(owner(ptr), FREE, 0, base, *(base as *const i64));
	}
}

// The allocator an `alloc` result came from.
unsafe fn owner(ptr: *const u8) -> *const Allocator {
	unsafe { ptr.sub(PREFIX).add(8) as *const Allocator }
}

// The refcount sitting before a buffer or box.
unsafe fn rc(p: *const u8) -> *mut i64 {
	unsafe { p.sub(8) as *mut i64 }
}

// The refcount of a box or buffer lent from the caller's frame.
pub const IMMORTAL: i64 = i64::MIN;

// Drop one ref, true at zero.
unsafe fn rc_dec(p: *const u8) -> bool {
	unsafe {
		*rc(p) -= 1;
		*rc(p) == 0
	}
}

// Copy `n` elements of `w` bytes.
unsafe fn copy_elems(src: *const u8, dst: *mut u8, n: i64, w: i64) {
	unsafe { std::ptr::copy_nonoverlapping(src, dst, (n * w) as usize) }
}

/// Allocate an element buffer with its refcount at data[-8], count starting at 1.
/// # Safety
/// `a` must point to a valid allocator record.
#[unsafe(export_name = "oi_buffer_alloc")]
pub unsafe extern "C" fn buffer_alloc(a: *const Allocator, bytes: i64) -> *mut u8 {
	unsafe {
		let base = alloc(a, bytes + 8);
		*(base as *mut i64) = 1;
		base.add(8)
	}
}

// Array header layout shared with the compiler (lower/array.rs, offsets 0/8/16/24).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Header {
	data: i64,
	len: i64,
	cap: i64,
	buf: i64,
}

// A counted array handle holding the given header.
unsafe fn new_header(a: *const Allocator, h: Header) -> *const Header {
	let out = unsafe { alloc(a, size_of::<Header>() as i64) } as *mut Header;
	unsafe { *out = h };
	out
}

// A counted array handle owning a fresh buffer of `len` elems.
unsafe fn fresh_header(a: *const Allocator, data: *mut u8, len: i64) -> *const Header {
	let data = data as i64;
	unsafe { new_header(a, Header { data, len, cap: len, buf: data }) }
}

/// Clone a header, sharing its buffer with a refcount bump.
/// # Safety
/// `header` must be null or point to a valid array header.
#[unsafe(export_name = "oi_array_share")]
pub unsafe extern "C" fn array_share(header: *const Header) -> *const Header {
	if header.is_null() {
		return header;
	}
	let h = unsafe { *header };
	// a kept lent vararg clones its boxes
	if h.data != 0 && unsafe { *rc(h.buf as *const u8) } == IMMORTAL {
		let boxes: Vec<_> = unsafe { array_elems(header).iter().map(|&b| ref_share(b as _) as i64).collect() };
		return array_of(&boxes, 8);
	}
	if h.data != 0 {
		unsafe { *rc(h.buf as *const u8) += 1 };
	}
	unsafe { new_header(owner(header.cast()), h) }
}

/// Drop one ref to an array.
/// The buffer frees at zero.
/// # Safety
/// `header` must be null or point to a valid array header.
#[unsafe(export_name = "oi_array_release")]
pub unsafe extern "C" fn array_release(header: *mut Header) {
	if header.is_null() {
		return;
	}
	let Header { buf, .. } = unsafe { *header };
	if buf != 0 && unsafe { rc_dec(buf as *const u8) } {
		unsafe { free((buf - 8) as *mut u8) };
	}
	unsafe { free(header as *mut u8) };
}

/// The element count the last handle to a buffer owns, 0 while shared.
/// # Safety
/// `header` must be null or point to a valid array header.
#[unsafe(export_name = "oi_array_owned")]
pub unsafe extern "C" fn array_owned(header: *const Header) -> i64 {
	match unsafe { header.as_ref() } {
		Some(&Header { buf, len, .. }) if buf != 0 && unsafe { *rc(buf as *const u8) } == 1 => len,
		_ => 0,
	}
}

/// Give a shared array its own buffer before a write, returning the elements copied.
/// Noop when the buffer is null or unshared.
/// # Safety
/// `header` must point to a valid array header.
#[unsafe(export_name = "oi_array_cow")]
pub unsafe extern "C" fn array_cow(a: *const Allocator, header: *mut Header, elem_size: i64) -> i64 {
	let Header { data, len, buf, .. } = unsafe { *header };
	if buf == 0 || unsafe { *rc(buf as *const u8) } <= 1 {
		return 0;
	}
	let new_data = unsafe { buffer_alloc(a, len * elem_size) };
	unsafe {
		copy_elems(data as *const u8, new_data, len, elem_size);
		*rc(buf as *const u8) -= 1;
		(*header).data = new_data as i64;
		(*header).buf = new_data as i64;
		(*header).cap = len;
	}
	len
}

/// A fresh array owning `elems`, each packed into `width` bytes.
pub fn array_of(elems: &[i64], width: i64) -> *const Header {
	let len = elems.len() as i64;
	let data = unsafe { buffer_alloc(system_allocator(), len * width) };
	for (i, v) in elems.iter().enumerate() {
		unsafe {
			std::ptr::copy_nonoverlapping(v.to_le_bytes().as_ptr(), data.add(i * width as usize), width as usize)
		};
	}
	unsafe { fresh_header(system_allocator(), data, len) }
}

/// Read an array header's elements as pointer-sized ints.
/// # Safety
/// `header` must point to a valid array header.
pub unsafe fn array_elems<'a>(header: *const Header) -> &'a [i64] {
	let Header { data, len, .. } = unsafe { *header };
	if data == 0 {
		&[]
	} else {
		unsafe { std::slice::from_raw_parts(data as *const i64, len as usize) }
	}
}

/// Copy the range of an array into a fresh array.
/// Panics if out of range.
/// # Safety
/// `header` must point to a valid array header.
#[unsafe(export_name = "oi_slice")]
pub unsafe extern "C" fn slice(
	a: *const Allocator,
	header: *const Header,
	start: i64,
	end: i64,
	elem_size: i64,
) -> *const Header {
	let Header { data, len, .. } = unsafe { *header };
	if start < 0 || start > end || end > len {
		eprintln!("slice range {start}..{end} out of bounds for array of length {len}");
		die();
	}
	let view_len = end - start;
	let new_data = unsafe { buffer_alloc(a, view_len * elem_size) };
	unsafe { copy_elems((data + start * elem_size) as *const u8, new_data, view_len, elem_size) };
	unsafe { fresh_header(a, new_data, view_len) }
}

/// View a range of a string through a fresh handle sharing the same bytes.
/// # Safety
/// `header` must point to a valid string header.
#[unsafe(export_name = "oi_str_slice")]
pub unsafe extern "C" fn str_slice(
	a: *const Allocator,
	header: *const StrHeader,
	start: i64,
	end: i64,
) -> *const StrHeader {
	let StrHeader { data, len, .. } = unsafe { *header };
	if start < 0 || start > end || end > len {
		eprintln!("slice range {start}..{end} out of bounds for string of length {len}");
		die();
	}
	unsafe { str_header(a, 0, data + start, end - start, str_share(header as *mut StrHeader)) }
}

/// Share a string handle, a noop on literals.
/// # Safety
/// `header` must be null or point to a valid string header.
#[unsafe(export_name = "oi_str_share")]
pub unsafe extern "C" fn str_share(header: *mut StrHeader) -> *mut StrHeader {
	if !header.is_null() && unsafe { (*header).rc } != IMMORTAL {
		unsafe { (*header).rc += 1 };
	}
	header
}

/// Give a string its own bytes, so only one thread counts them.
/// # Safety
/// `header` must be null or point to a valid string header, owned by the caller.
#[unsafe(export_name = "oi_str_unshare")]
pub unsafe extern "C" fn str_unshare(a: *const Allocator, header: *mut StrHeader) -> *mut StrHeader {
	if header.is_null() || unsafe { (*header).rc == IMMORTAL || ((*header).rc == 1 && (*header).owner.is_null()) } {
		return header;
	}
	let out = str_new(a, unsafe { str_bytes(header) });
	unsafe { str_release(header) };
	out as *mut StrHeader
}

/// Drop one ref to a string, freeing it and releasing its owner at zero.
/// # Safety
/// `header` must be null or point to a valid string header.
#[unsafe(export_name = "oi_str_release")]
pub unsafe extern "C" fn str_release(header: *mut StrHeader) {
	if header.is_null() || unsafe { (*header).rc } == IMMORTAL {
		return;
	}
	unsafe {
		(*header).rc -= 1;
		if (*header).rc == 0 {
			str_release((*header).owner);
			free(header.cast());
		}
	}
}

/// Write a `mut` slice projection back into its parent buffer at `lo`.
/// # Safety
/// `parent` and `src` must point to valid array headers.
#[unsafe(export_name = "oi_array_write_back")]
pub unsafe extern "C" fn array_write_back(parent: *mut Header, lo: i64, len: i64, src: *const Header, elem_size: i64) {
	let Header { data, len: slen, .. } = unsafe { *src };
	if slen != len {
		fatal!("projection changed length: expected {len} elements, got {slen}");
	}
	unsafe {
		copy_elems(
			data as *const u8,
			((*parent).data + lo * elem_size) as *mut u8,
			len,
			elem_size,
		);
	}
}

// Move an array's elements `front` slots into a buffer of `total`.
unsafe fn rebuffer(a: *const Allocator, header: *mut Header, total: i64, front: i64, elem_size: i64) {
	let Header { data, len, cap, buf } = unsafe { *header };
	let bytes = total * elem_size;
	let own = buf != 0 && data + cap * elem_size == buf + bytes;
	unsafe {
		let new_buf = if own { buf } else { buffer_alloc(a, bytes) as i64 };
		let new_data = new_buf + front * elem_size;
		std::ptr::copy(data as *const u8, new_data as *mut u8, (len * elem_size) as usize);
		if !own && buf != 0 {
			free((buf - 8) as *mut u8);
		}
		(*header).data = new_data;
		(*header).cap = total - front;
		(*header).buf = new_buf;
	}
}

/// Ensure the array has capacity for at least `min_cap` elements.
/// # Safety
/// `header` must point to a valid array header.
#[unsafe(export_name = "oi_array_reserve")]
pub unsafe extern "C" fn array_reserve(a: *const Allocator, header: *mut Header, min_cap: i64, elem_size: i64) {
	let Header { data, len, cap, buf } = unsafe { *header };
	if min_cap <= cap {
		return;
	}
	let room = if data > buf { (data - buf) / elem_size } else { 0 };
	let grown = (cap.max(1) * 2).max(min_cap);
	let slides = room >= len.max(1) && min_cap <= cap + room;
	unsafe { rebuffer(a, header, if slides { cap + room } else { grown }, 0, elem_size) };
}

/// Open room before the first element of an array that has none.
/// # Safety
/// `header` must point to a valid array header.
#[unsafe(export_name = "oi_array_reserve_front")]
pub unsafe extern "C" fn array_reserve_front(a: *const Allocator, header: *mut Header, elem_size: i64) {
	let Header { len, cap, .. } = unsafe { *header };
	let total = if (cap - len) * 2 > len { cap } else { cap.max(1) * 2 };
	unsafe { rebuffer(a, header, total, (total - len + 1) / 2, elem_size) };
}

/// Append all elements of `src` to `dst`, growing dst's buffer as needed.
/// # Safety
/// `dst` and `src` must point to valid array headers.
#[unsafe(export_name = "oi_array_extend")]
pub unsafe extern "C" fn array_extend(a: *const Allocator, dst: *mut Header, src: *const Header, elem_size: i64) {
	let dst_len = unsafe { (*dst).len };
	let Header { data: src_data, len: src_len, .. } = unsafe { *src };
	unsafe { array_reserve(a, dst, dst_len + src_len, elem_size) };
	unsafe {
		let dst_data = (*dst).data as *mut u8;
		let dst_tail = dst_data.add((dst_len * elem_size) as usize);
		copy_elems(src_data as *const u8, dst_tail, src_len, elem_size);
		(*dst).len = dst_len + src_len;
	}
}

/// Share a `&T`, bumping its refcount.
/// # Safety
/// `ptr` must point to a valid boxed struct's field slots (or be null).
#[unsafe(export_name = "oi_ref_share")]
pub unsafe extern "C" fn ref_share(ptr: *mut u8) -> *mut u8 {
	if ptr.is_null() {
		return ptr;
	}

	unsafe {
		// a kept lent `any` clones out of the caller's frame
		if *rc(ptr) == IMMORTAL {
			let out = box_alloc(system_allocator(), 16, desc(ptr));
			std::ptr::copy_nonoverlapping(ptr, out, 16);
			value_hook(desc(ptr), 3, out.cast());
			return out;
		}
		*rc(ptr) += 1;
	}

	ptr
}

// An array buffer in the box graph, holding boxes or `elem` structs.
#[derive(Clone, Copy)]
struct Buf<'a> {
	header: &'a Header,
	elem: *const i64,
}

// Walk a box's trace descriptor, calling `visit` on each live ref slot and cyclic array buffer.
// Other handles aren't graph edges, so when `drop` they're only released.
unsafe fn trace(fields: *mut u8, desc: *const i64, drop: bool, visit: &mut dyn FnMut(*mut u8, Option<Buf>)) {
	if desc.is_null() {
		return;
	}

	unsafe {
		let mut p = desc.add(5);
		for _ in 0..*desc {
			let (kind, at) = (SlotKind::from_i64(*p & 7), fields.add((*p & !7) as usize));
			let child = p.add(1) as *const *const i64;
			p = p.add(1 + matches!(kind, SlotKind::Struct | SlotKind::Elems | SlotKind::Refs) as usize);

			let slot = *(at as *const *mut u8);
			if slot.is_null() {
				continue;
			}

			match kind {
				SlotKind::Ref => visit(slot, None),
				SlotKind::Struct => trace(slot, *child, drop, &mut *visit),
				SlotKind::Array if drop => array_release(slot.cast()),
				SlotKind::Map if drop => map_release(slot.cast()),
				SlotKind::Str if drop => str_release(slot.cast()),
				SlotKind::Refs => {
					let header = &*(slot as *const Header);
					if header.buf != 0 {
						visit(header.buf as _, Some(Buf { header, elem: *child }));
					}
					if drop {
						free(slot);
					}
				}
				SlotKind::Elems if drop => value_hook(*child, 2, at.cast()),
				SlotKind::Array | SlotKind::Map | SlotKind::Str | SlotKind::Elems => {}
			}
		}
	}
}

// Visit a node's ref edges.
unsafe fn children(s: *mut u8, array: Option<Buf>, drop: bool, visit: &mut dyn FnMut(*mut u8, Option<Buf>)) {
	let Some(Buf { header, elem }) = array else {
		return unsafe { trace(s, desc(s), drop, visit) };
	};
	for &e in unsafe { array_elems(header) }.iter().filter(|&&e| e != 0) {
		if elem.is_null() {
			visit(e as _, None);
		} else {
			unsafe { trace(e as _, elem, drop, visit) };
			if drop {
				unsafe { free(e as _) };
			}
		}
	}
}

thread_local! {
	// Boxes whose non-zero release marked them as possible cycle roots.
	static ROOTS: ManuallyDrop<RefCell<HashSet<usize>>> = ManuallyDrop::new(RefCell::new(HashSet::new()));
	// Root count that triggers a collection.
	static THRESHOLD: Cell<usize> = const { Cell::new(10_000) };
}

// The descriptor (box[-16]).
unsafe fn desc(s: *mut u8) -> *const i64 {
	unsafe { *(s.sub(16) as *const *const i64) }
}

/// Drop one ref to a boxed struct.
/// # Safety
/// `ptr` must be null or point to a valid boxed struct's field slots.
#[unsafe(export_name = "oi_ref_release")]
pub unsafe extern "C" fn ref_release(ptr: *mut u8) {
	if ptr.is_null() || unsafe { *rc(ptr) } == IMMORTAL {
		return;
	}
	unsafe {
		if rc_dec(ptr) {
			// remove freed boxes to avoid `collect_cycles` walking freed memory
			ROOTS.with(|r| r.borrow_mut().remove(&(ptr as usize)));
			value_hook(desc(ptr), 2, ptr.cast());
			free(ptr.sub(16));
		} else if !desc(ptr).is_null() && *desc(ptr).add(1) != 0 {
			// still alive and can reach a ref, a possible cycle root
			let n = ROOTS.with(|r| {
				let mut r = r.borrow_mut();
				r.insert(ptr as usize);
				r.len()
			});
			if n >= THRESHOLD.get() {
				THRESHOLD.set((n.saturating_sub(collect_cycles()) * 2).max(10_000));
			}
		}
	}
}

#[derive(PartialEq)]
enum Color {
	Gray,
	White,
	Black,
}

/// Bacon-Rajan synchronous trial deletion over the buffered cyclic roots.
/// Returns how many boxes it freed.
pub fn collect_cycles() -> usize {
	let roots = ROOTS.with(|r| std::mem::take(&mut *r.borrow_mut()));
	let mut c = HashMap::new();
	for &s in &roots {
		mark_gray(s as *mut u8, None, &mut c);
	}
	for &s in &roots {
		scan(s as *mut u8, None, &mut c);
	}
	let freed = c.values().filter(|&k| *k == Color::White).count();
	for &s in &roots {
		collect_white(s as *mut u8, None, &mut c);
	}
	freed
}

// Attempt to decrement children, painting the candidate subgraph gray.
fn mark_gray(s: *mut u8, array: Option<Buf>, c: &mut HashMap<usize, Color>) {
	if c.insert(s as usize, Color::Gray) == Some(Color::Gray) {
		return;
	}
	unsafe {
		children(s, array, false, &mut |t, array| {
			*rc(t) -= 1;
			mark_gray(t, array, c);
		})
	};
}

// Scan and repaint nodes based on refcounts.
fn scan(s: *mut u8, array: Option<Buf>, c: &mut HashMap<usize, Color>) {
	if c.get(&(s as usize)) != Some(&Color::Gray) {
		return;
	}
	if unsafe { *rc(s) } > 0 {
		scan_black(s, array, c);
	} else {
		c.insert(s as usize, Color::White);
		unsafe { children(s, array, false, &mut |t, array| scan(t, array, c)) };
	}
}

fn scan_black(s: *mut u8, array: Option<Buf>, c: &mut HashMap<usize, Color>) {
	c.insert(s as usize, Color::Black);
	unsafe {
		children(s, array, false, &mut |t, array| {
			*rc(t) += 1;
			if c.get(&(t as usize)) != Some(&Color::Black) {
				scan_black(t, array, c);
			}
		})
	};
}

// Free the white subgraph.
fn collect_white(s: *mut u8, array: Option<Buf>, c: &mut HashMap<usize, Color>) {
	if c.get(&(s as usize)) != Some(&Color::White) {
		return;
	}
	c.insert(s as usize, Color::Black);
	unsafe {
		// skips Drop, because a release thunk would double-free refs
		children(s, array, true, &mut |t, array| collect_white(t, array, c));
		// a buffer has no descriptor word
		free(s.sub(if array.is_some() { 8 } else { 16 }));
	}
}

// Whether the leak checker reports at exit.
#[unsafe(export_name = "oi_leak_check")]
pub extern "C" fn leak_check() -> isize {
	static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("OI_LEAK_CHECK").is_some());
	*ON as isize
}

#[unsafe(export_name = "oi_epilogue")]
pub extern "C" fn epilogue() {
	collect_cycles();

	if leak_check() != 0 {
		let live = LIVE.lock().unwrap();
		eprintln!("leaked allocations: {}", live.len());

		let mut counts = BTreeMap::new();
		live.values().flatten().for_each(|name| *counts.entry(name).or_insert(0) += 1);

		counts.iter().for_each(|(name, count)| eprintln!("  {name} {count}"));
	}
}

// The root context's `core.Logger`.
fn logger_record() -> *const i64 {
	static LOGGER: OnceLock<usize> = OnceLock::new();
	*LOGGER.get_or_init(|| Box::leak(Box::new([0i64; 3])).as_ptr() as usize) as *const i64
}

// The root context's `core.Rng`.
// fastrand's per-thread wyrand, seeded from OS entropy.
fn rng_record() -> *const i64 {
	static RNG: OnceLock<usize> = OnceLock::new();
	*RNG.get_or_init(|| Box::leak(Box::new([rng_proc as *const () as i64, 0])).as_ptr() as usize) as *const i64
}

extern "C" fn rng_proc(_: *mut u8) -> u64 {
	fastrand::u64(..)
}

/// Reseed this thread's root generator. No effect on a custom `ctx.rand`.
#[unsafe(export_name = "oi_rand_seed")]
pub extern "C" fn rand_seed(seed: u64) {
	fastrand::seed(seed)
}

// Free this thread's `ROOTS` and `BUF`.
extern "C" fn free_tls(_: *mut libc::c_void) {
	collect_cycles();
	BUF.with(|buf| std::mem::take(&mut *buf.borrow_mut()));
}

// Runs `free_tls` as a thread exits, until the runtime unloads.
static EXIT_KEY: LazyLock<Option<libc::pthread_key_t>> = LazyLock::new(|| unsafe {
	extern "C" fn delete() {
		unsafe { libc::pthread_key_delete(EXIT_KEY.unwrap()) };
	}
	let mut key = 0;
	(libc::pthread_key_create(&mut key, Some(free_tls)) == 0 && libc::atexit(delete) == 0).then_some(key)
});

// A slot per `core.Context` field, with room for amendments.
pub const CTX_FIELDS: usize = 28;
thread_local! {
	static CTX_ROOT: RefCell<[i64; CTX_FIELDS]> = const { RefCell::new([0; CTX_FIELDS]) };
}

// The thread's root `core.Context`, bound by `main`, `@test` and `@c` bodies.
#[unsafe(export_name = "oi_ctx_root")]
pub extern "C" fn ctx_root() -> *mut i64 {
	CTX_ROOT.with(|c| {
		let root: *mut i64 = c.as_ptr().cast();
		unsafe {
			if *root == 0 {
				*root = system_allocator() as i64;
				*root.add(2) = logger_record() as i64;
				*root.add(4) = rng_record() as i64;

				if let Some(key) = *EXIT_KEY {
					libc::pthread_setspecific(key, std::ptr::dangling());
				}
			}
		}
		root
	})
}

static ARGS: OnceLock<Vec<CString>> = OnceLock::new();

/// Record the process arguments, once, for `os.args`.
/// # Safety
/// `argv` must point to `argc` live NUL-terminated strings.
pub unsafe fn set_args(argc: i32, argv: *const *const c_char) {
	let args = (0..argc.max(0)).map(|i| unsafe { CStr::from_ptr(*argv.add(i as usize)) }.to_owned());
	let _ = ARGS.set(args.collect());
}

/// Run `entry` as the C `main`, on a big stack so deep recursion doesn't overflow.
/// # Safety
/// `argv` must point to `argc` live NUL-terminated strings.
#[unsafe(export_name = "oi_main")]
pub unsafe extern "C" fn run_main(argc: i32, argv: *const *const c_char, entry: extern "C" fn()) -> i32 {
	unsafe { set_args(argc, argv) };
	let worker = std::thread::Builder::new()
		.stack_size(1 << 30)
		.spawn(move || (entry(), epilogue()));
	worker.expect("spawn").join().expect("join");
	0
}

// Argument count the process was given.
#[unsafe(export_name = "oi_argc")]
pub extern "C" fn argc() -> i64 {
	ARGS.get().map_or(0, |a| a.len() as i64)
}

// The `i`th argument, or null when out of range.
#[unsafe(export_name = "oi_argv")]
pub extern "C" fn argv(i: i64) -> *const c_char {
	let arg = ARGS.get().and_then(|a| a.get(i as usize));
	arg.map_or(std::ptr::null(), |a| a.as_ptr())
}

// Get dirent name.
#[unsafe(export_name = "oi_dirent_name")]
pub extern "C" fn dirent_name(e: *const u8) -> *const c_char {
	let off = if cfg!(target_os = "macos") { 21 } else { 19 };
	e.wrapping_add(off).cast()
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum MapKey {
	Raw(i64),
	Str(Vec<u8>),
	Key(Compound),
}

// A compound key's bits, hashed and compared through its map's key hooks.
#[derive(Clone, Eq)]
struct Compound {
	bits: i64,
	hooks: *const i64,
}

impl PartialEq for Compound {
	fn eq(&self, other: &Self) -> bool {
		let mut pair = [self.bits, other.bits];
		unsafe { value_hook(self.hooks, 1, pair.as_mut_ptr()) };
		pair[0] != 0
	}
}

impl Hash for Compound {
	fn hash<H: Hasher>(&self, state: &mut H) {
		let mut hash = self.bits;
		unsafe { value_hook(self.hooks, 0, &mut hash) };
		state.write_i64(hash);
	}
}

impl MapKey {
	// Run a compound key's release or copy hook on its bits.
	fn hook(&mut self, hook: usize) {
		if let MapKey::Key(key) = self {
			unsafe { value_hook(key.hooks, hook, &mut key.bits) };
		}
	}
}

fn map_key(hooks: *const i64, tag: i64, bits: i64) -> MapKey {
	match Tag::from_i64(tag) {
		Tag::Str => MapKey::Str(unsafe { str_bytes(bits as *const StrHeader) }.to_vec()),
		Tag::Key => MapKey::Key(Compound { bits, hooks }),
		_ => MapKey::Raw(bits),
	}
}

pub struct OiMap {
	entries: IndexMap<MapKey, i64>,
	rc: i64,
	desc: *const i64,
	keys: *const i64,
}

unsafe fn value_hook(desc: *const i64, hook: usize, slot: *mut i64) {
	if !desc.is_null() {
		let thunk: unsafe extern "C" fn(*mut i64) = unsafe { std::mem::transmute(*desc.add(hook)) };
		unsafe { thunk(slot) };
	}
}

// Only the box routes through the given allocator. The entries stay on the heap.
unsafe fn map_box(a: *const Allocator, map: OiMap) -> *mut OiMap {
	unsafe {
		let out = alloc(a, size_of::<OiMap>() as i64) as *mut OiMap;
		std::ptr::write(out, map);
		out
	}
}

#[unsafe(export_name = "oi_map_new")]
pub unsafe extern "C" fn map_new(a: *const Allocator, desc: *const i64, keys: *const i64) -> *mut OiMap {
	let entries = IndexMap::new();
	unsafe { map_box(a, OiMap { entries, rc: 1, desc, keys }) }
}

/// Drop one ref to a map.
/// The box frees at zero.
/// # Safety
/// `map` must be null or a valid live `OiMap` pointer.
#[unsafe(export_name = "oi_map_release")]
pub unsafe extern "C" fn map_release(map: *mut OiMap) {
	if map.is_null() {
		return;
	}
	unsafe { (*map).rc -= 1 };
	if unsafe { (*map).rc } == 0 {
		unsafe {
			let desc = (*map).desc;
			for (key, value) in (*map).entries.iter_mut2() {
				key.hook(2);
				value_hook(desc, 2, value);
			}
			std::ptr::drop_in_place(map);
			free(map.cast());
		}
	}
}

/// Release a map whose values moved out.
/// # Safety
/// `map` must be a valid, live `OiMap` pointer.
#[unsafe(export_name = "oi_map_forget")]
pub unsafe extern "C" fn map_forget(map: *mut OiMap) {
	unsafe {
		debug_assert_eq!((*map).rc, 1, "a moved map is unshared");
		(*map).entries.drain(..).for_each(|(mut k, _)| k.hook(2));
		map_release(map);
	}
}

/// Share a map handle.
/// RC bump.
/// # Safety
/// `map` must be null or a valid, live `OiMap` pointer.
#[unsafe(export_name = "oi_map_share")]
pub unsafe extern "C" fn map_share(map: *mut OiMap) -> *mut OiMap {
	if !map.is_null() {
		unsafe { (*map).rc += 1 };
	}
	map
}

/// Give a shared map its own entries before a write.
/// # Safety
/// `map` must be a valid, live `OiMap` pointer.
#[unsafe(export_name = "oi_map_cow")]
pub unsafe extern "C" fn map_cow(a: *const Allocator, map: *mut OiMap) -> *mut OiMap {
	if unsafe { (*map).rc } <= 1 {
		return map;
	}
	unsafe { (*map).rc -= 1 };
	let (mut entries, desc, keys) = unsafe { ((*map).entries.clone(), (*map).desc, (*map).keys) };
	for (key, value) in entries.iter_mut2() {
		key.hook(3);
		unsafe { value_hook(desc, 3, value) };
	}
	unsafe { map_box(a, OiMap { entries, rc: 1, desc, keys }) }
}

/// # Safety
/// `map` must be a valid, live `OiMap` pointer.
#[unsafe(export_name = "oi_map_get")]
pub unsafe extern "C" fn map_get(map: *mut OiMap, tag: i64, bits: i64) -> i64 {
	let mut value = 0;
	if unsafe { map_find(map, tag, bits, &mut value) } == 0 {
		fatal!("key not found in map");
	}
	value
}

/// Set a map entry, cloning shared entries first.
/// # Safety
/// `map` must be a valid, live `OiMap` pointer.
#[unsafe(export_name = "oi_map_set")]
pub unsafe extern "C" fn map_set(a: *const Allocator, map: *mut OiMap, tag: i64, bits: i64, value: i64) -> *mut OiMap {
	let map = unsafe { &mut *map_cow(a, map) };
	match map.entries.insert_full(map_key(map.keys, tag, bits), value) {
		(_, Some(mut old)) => unsafe { value_hook(map.desc, 2, &mut old) },
		(at, None) => map.entries.get_index_mut2(at).expect("just inserted").0.hook(3),
	}
	map
}

/// Remove a map entry if present, cloning shared entries first.
/// # Safety
/// `map` must be a valid, live `OiMap` pointer.
#[unsafe(export_name = "oi_map_delete")]
pub unsafe extern "C" fn map_delete(a: *const Allocator, map: *mut OiMap, tag: i64, bits: i64) -> *mut OiMap {
	let map = unsafe { &mut *map_cow(a, map) };
	if let Some((mut key, mut old)) = map.entries.shift_remove_entry(&map_key(map.keys, tag, bits)) {
		key.hook(2);
		unsafe { value_hook(map.desc, 2, &mut old) };
	}
	map
}

/// The number of entries in a map.
/// # Safety
/// `map` must be a valid, live `OiMap` pointer.
#[unsafe(export_name = "oi_map_len")]
pub unsafe extern "C" fn map_len(map: *mut OiMap) -> i64 {
	unsafe { &*map }.entries.len() as i64
}

/// Look a key up and write its value to `out` if found.
/// # Safety
/// `map` must be a valid, live `OiMap` pointer and `out` a writable i64 slot.
#[unsafe(export_name = "oi_map_find")]
pub unsafe extern "C" fn map_find(map: *mut OiMap, tag: i64, bits: i64, out: *mut i64) -> i64 {
	let map = unsafe { &*map };
	let Some(v) = map.entries.get(&map_key(map.keys, tag, bits)) else {
		return 0;
	};
	unsafe { *out = *v };
	1
}

/// The keys or values of a map as an array the caller releases.
/// # Safety
/// `map` must be a valid, live `OiMap` pointer.
#[unsafe(export_name = "oi_map_entries")]
pub unsafe extern "C" fn map_entries(map: *mut OiMap, keys: i64, width: i64) -> *const Header {
	let map = unsafe { &*map };
	let bits: Vec<i64> = match keys {
		0 => map.entries.values().copied().collect(),
		_ => map.entries.keys().map(key_bits).collect(),
	};
	array_of(&bits, width)
}

fn key_bits(key: &MapKey) -> i64 {
	match key {
		MapKey::Raw(bits) => *bits,
		MapKey::Str(bytes) => str_new(system_allocator(), bytes) as i64,
		MapKey::Key(key) => {
			let mut bits = key.bits;
			unsafe { value_hook(key.hooks, 3, &mut bits) };
			bits
		}
	}
}

/// The key or value of the entry at `at`.
/// # Safety
/// `map` must be a valid, live `OiMap` pointer with an entry at `at`.
#[unsafe(export_name = "oi_map_at")]
pub unsafe extern "C" fn map_at(map: *mut OiMap, at: i64, key: i64) -> i64 {
	let (k, v) = unsafe { &(*map).entries }.get_index(at as usize).expect("an entry at `at`");
	if key != 0 { key_bits(k) } else { *v }
}

/// The value slot of the entry at `at`.
/// # Safety
/// `map` must be a valid, live `OiMap` pointer with an entry at `at`.
#[unsafe(export_name = "oi_map_slot")]
pub unsafe extern "C" fn map_slot(map: *mut OiMap, at: i64) -> *mut i64 {
	unsafe { &mut (*map).entries }
		.get_index_mut(at as usize)
		.expect("an entry at `at`")
		.1
}

/// Run a boxed fn on a new, detached thread, with that thread's root context.
/// Releases it, then sends its packet on `done` and closes `done`.
/// # Safety
/// `job` must be an owned `any` holding a fn returning a `^Packet`, `done` from `oi_chan_new`.
#[unsafe(export_name = "oi_thread_spawn")]
pub unsafe extern "C" fn thread_spawn(job: usize, done: &'static Chan) {
	unsafe { chan_retain(done) };
	std::thread::spawn(move || unsafe {
		let f = *((job + 8) as *const *mut u8);
		let call: unsafe extern "C" fn(*mut i64, *mut u8) -> usize = std::mem::transmute(*(f as *const usize));
		let packet = call(ctx_root(), f);

		ref_release(job as *mut u8);
		free_tls(std::ptr::null_mut());
		chan_send(done, 0, packet, -1);
		chan_close(done);
		chan_release(done);
	});
}

/// Write ends of the pipes `oi_signal_pipe` feeds, by signal number.
static SIGNAL_PIPES: [AtomicI32; 65] = [const { AtomicI32::new(-1) }; 65];

#[cfg(target_os = "android")]
use libc::__errno as errno_location;
#[cfg(not(any(target_os = "android", target_os = "macos")))]
use libc::__errno_location as errno_location;
#[cfg(target_os = "macos")]
use libc::__error as errno_location;

extern "C" fn signal_forward(sig: libc::c_int) {
	let pipe = SIGNAL_PIPES[sig as usize].load(Ordering::Relaxed);
	unsafe {
		let errno = *errno_location();
		libc::write(pipe, [0u8].as_ptr().cast(), 1);
		*errno_location() = errno;
	}
}

/// Read ends of the pipes `oi_signal_pipe` made, by signal number.
static SIGNAL_READS: Mutex<[i32; 65]> = Mutex::new([-1; 65]);

/// The read end of a pipe that gets a byte per signal, or -1.
/// Calls for the same signal share the pipe.
#[unsafe(export_name = "oi_signal_pipe")]
pub extern "C" fn signal_pipe(sig: i32) -> i32 {
	if !(1..65).contains(&sig) {
		return -1;
	}

	let read = &mut SIGNAL_READS.lock().unwrap()[sig as usize];
	let mut ends = [0; 2];
	if *read != -1 || unsafe { libc::pipe(ends.as_mut_ptr()) } != 0 {
		return *read;
	}

	*read = ends[0];
	SIGNAL_PIPES[sig as usize].store(ends[1], Ordering::Relaxed);

	unsafe {
		// macOS
		libc::fcntl(ends[0], libc::F_SETFD, libc::FD_CLOEXEC);
		libc::fcntl(ends[1], libc::F_SETFD, libc::FD_CLOEXEC);

		libc::fcntl(ends[1], libc::F_SETFL, libc::O_NONBLOCK);
		// signal() is SA_RESTART on glibc and musl
		libc::signal(sig, signal_forward as *const () as libc::sighandler_t);
	}
	ends[0]
}

/// Wait while `blocked`, up to `ns`, forever when negative.
fn wait_on<'a, S>(m: &'a Mutex<S>, cv: &Condvar, ns: i64, blocked: impl FnMut(&mut S) -> bool) -> MutexGuard<'a, S> {
	let guard = m.lock().unwrap();
	if ns < 0 {
		return cv.wait_while(guard, blocked).unwrap();
	}
	cv.wait_timeout_while(guard, Duration::from_nanos(ns as u64), blocked)
		.unwrap()
		.0
}

/// Wakes a `select!`. Watched chans fire it, `within` caps its next sleep.
pub struct Signal {
	state: Mutex<(bool, i64)>,
	cv: Condvar,
}

#[unsafe(export_name = "oi_signal_new")]
pub extern "C" fn signal_new() -> *const Signal {
	Arc::into_raw(Arc::new(Signal {
		state: Mutex::new((false, i64::MAX)),
		cv: Condvar::new(),
	}))
}

/// # Safety
/// `sig` must come from `oi_signal_new`.
#[unsafe(export_name = "oi_signal_release")]
pub unsafe extern "C" fn signal_release(sig: *const Signal) {
	unsafe { Arc::decrement_strong_count(sig) }
}

/// Cap the next sleep at `ns`.
#[unsafe(export_name = "oi_signal_within")]
pub extern "C" fn signal_within(sig: &Signal, ns: i64) {
	let mut state = sig.state.lock().unwrap();
	state.1 = state.1.min(ns.max(0));
}

/// Sleep until fired or the cap passes, then rearm.
#[unsafe(export_name = "oi_signal_sleep")]
pub extern "C" fn signal_sleep(sig: &Signal) {
	let ns = sig.state.lock().unwrap().1;
	*wait_on(&sig.state, &sig.cv, ns, |(fired, _)| !*fired) = (false, i64::MAX);
}

#[derive(Default)]
pub struct Chan {
	queue: Mutex<Queue>,
	cv: Condvar,
	watchers: Mutex<Vec<Arc<Signal>>>,
}

impl Chan {
	// Wake blocked peers, and fire each watcher once.
	fn wake(&self) {
		self.cv.notify_all();
		for sig in self.watchers.lock().unwrap().drain(..) {
			sig.state.lock().unwrap().0 = true;
			sig.cv.notify_all();
		}
	}
}

impl Drop for Chan {
	fn drop(&mut self) {
		let queue = &mut self.queue.get_mut().unwrap().0;
		queue.drain(..).for_each(|v| unsafe { ref_release(v as *mut u8) });
	}
}

#[unsafe(export_name = "oi_chan_new")]
pub extern "C" fn chan_new() -> *const Chan {
	Arc::into_raw(Arc::default())
}

/// # Safety
/// `c` must come from `oi_chan_new`.
#[unsafe(export_name = "oi_chan_retain")]
pub unsafe extern "C" fn chan_retain(c: *const Chan) {
	unsafe { Arc::increment_strong_count(c) }
}

/// # Safety
/// `c` must come from `oi_chan_new`.
#[unsafe(export_name = "oi_chan_release")]
pub unsafe extern "C" fn chan_release(c: *const Chan) {
	unsafe { Arc::decrement_strong_count(c) }
}

type Queue = (VecDeque<usize>, bool);

/// Queue a value, waiting up to `ns` while queue is at `cap`.
/// # Safety
/// `v` must be an owned box.
#[unsafe(export_name = "oi_chan_send")]
pub unsafe extern "C" fn chan_send(chan: &Chan, cap: i64, v: usize, ns: i64) -> i64 {
	let full = |(queue, closed): &mut Queue| !*closed && cap > 0 && queue.len() >= cap as usize;
	let mut queue = wait_on(&chan.queue, &chan.cv, ns, full);
	if queue.1 || full(&mut queue) {
		unsafe { ref_release(v as *mut u8) };
		return 0;
	}
	queue.0.push_back(v);
	chan.wake();
	1
}

/// Take the next box, waiting up to `ns` while empty.
#[unsafe(export_name = "oi_chan_recv")]
pub extern "C" fn chan_recv(chan: &Chan, ns: i64) -> usize {
	let mut queue = wait_on(&chan.queue, &chan.cv, ns, |(queue, closed)| {
		queue.is_empty() && !*closed
	});
	chan.wake();
	queue.0.pop_front().unwrap_or(0)
}

#[unsafe(export_name = "oi_chan_closed")]
pub extern "C" fn chan_closed(chan: &Chan) -> i64 {
	chan.queue.lock().unwrap().1 as i64
}

/// Retain and return the `n`th queued box without taking it, 0 past the end.
#[unsafe(export_name = "oi_chan_peek")]
pub extern "C" fn chan_peek(chan: &Chan, n: i64) -> usize {
	let v = chan.queue.lock().unwrap().0.get(n as usize).copied().unwrap_or(0);
	if v != 0 {
		unsafe { *rc(v as *const u8) += 1 };
	}
	v
}

#[unsafe(export_name = "oi_chan_close")]
pub extern "C" fn chan_close(chan: &Chan) {
	chan.queue.lock().unwrap().1 = true;
	chan.wake();
}

/// Fire `sig` on the chan's next send, recv or close.
/// # Safety
/// `sig` must come from `oi_signal_new`.
#[unsafe(export_name = "oi_chan_watch")]
pub unsafe extern "C" fn chan_watch(chan: &Chan, sig: *const Signal) {
	let mut watchers = chan.watchers.lock().unwrap();
	if !watchers.iter().any(|w| Arc::as_ptr(w) == sig) {
		unsafe { Arc::increment_strong_count(sig) };
		watchers.push(unsafe { Arc::from_raw(sig) });
	}
}
