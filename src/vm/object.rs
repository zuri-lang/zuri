use num_bigint::BigInt;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::any::Any;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use crate::vm::chunk::Chunk;
use crate::vm::value::Value;
use crate::vm::vm::VM;

/// Number of object slots per chunk. Chosen so a chunk is a few hundred
/// KB; large enough to amortize the cost of growing, small enough that
/// early GC cycles don't need to wait for one huge chunk to fill before
/// the free list has anything to give back.
const CHUNK_SIZE: usize = 8192;

/// Backing storage for `Obj::List`; re-exported from `vm::list`,
/// which explains why it is a hand-rolled `#[repr(C)]` vector rather
/// than `Vec` or a `SmallVec`.
pub use crate::vm::list::ListStorage;

/// The payload of `Obj::Str`: a flat string or a rope, and a flag that
/// says which, along with what is known about the text.
///
/// A rope keeps its pieces in the space a flat string keeps its
/// `String`, so building one costs a nursery slot and nothing from the
/// system allocator. The flag decides which of the two is live; it reads
/// `STR_ROPE` exactly while the pieces are, and every other value means
/// the `String` is.
///
/// The text is written once: at allocation, or when a rope is assembled
/// the first time something reads it, through the same shared reference
/// every reader holds. Text that has been read never changes, so a
/// borrowed `&str` stays valid for as long as the object does.
#[repr(C)]
pub struct ObjStr {
  repr: std::cell::UnsafeCell<StrRepr>,
  form: Cell<u8>,
}

#[repr(C)]
union StrRepr {
  flat: std::mem::ManuallyDrop<Flat>,
  rope: std::mem::ManuallyDrop<Rope>,
}

/// A flat string's text, and the character index a long non-ASCII one
/// builds the first time something reaches into it by character. The
/// index sits in the room a rope leaves over, so it costs a string
/// nothing until it is built.
#[repr(C)]
struct Flat {
  text: String,
  chars: std::cell::OnceCell<Box<CharIndex>>,
}

impl Flat {
  fn new(text: String) -> Self {
    Self {
      text,
      chars: std::cell::OnceCell::new(),
    }
  }
}

/// Where every `STRIDE`th character of a non-ASCII string starts.
///
/// Zuri indexes strings by character, and in UTF-8 the only way to find
/// where character `n` starts is to walk the `n` before it. The index
/// keeps that walk under `STRIDE` characters wherever `n` falls, so
/// slicing, indexing and searching from an offset cost the same at the
/// end of a long string as at its start.
struct CharIndex {
  /// Byte offset of character `i * STRIDE`, for every such character
  /// the text has.
  starts: Box<[u32]>,
  /// How many characters the text holds.
  chars: usize,
}

impl CharIndex {
  const STRIDE: usize = 64;

  /// Shorter strings are walked instead. The walk costs no more than a
  /// lookup would, and a short string indexed once is not worth an
  /// allocation.
  const MIN_BYTES: usize = STR_INDEXED_FROM;

  fn build(text: &str) -> Self {
    let mut starts = Vec::with_capacity(text.len() / Self::STRIDE + 1);
    let mut chars = 0;

    for (offset, byte) in text.bytes().enumerate() {
      if is_char_start(byte) {
        if chars % Self::STRIDE == 0 {
          starts.push(offset as u32);
        }
        chars += 1;
      }
    }

    Self {
      starts: starts.into_boxed_slice(),
      chars,
    }
  }

  /// Byte offset of character `index`, which must not be past the end.
  fn byte_offset(&self, text: &str, index: usize) -> usize {
    if index == self.chars {
      return text.len();
    }

    let bytes = text.as_bytes();
    let mut offset = self.starts[index / Self::STRIDE] as usize;
    for _ in 0..index % Self::STRIDE {
      offset += utf8_width(bytes[offset]);
    }
    offset
  }

  /// Character index of byte `offset`, which must start a character or
  /// sit at the end.
  fn char_offset(&self, text: &str, offset: usize) -> usize {
    let block = self
      .starts
      .partition_point(|&start| start as usize <= offset)
      - 1;
    let from = self.starts[block] as usize;
    block * Self::STRIDE + count_chars(&text.as_bytes()[from..offset])
  }
}

/// Whether `byte` begins a UTF-8 character rather than continuing one.
#[inline]
fn is_char_start(byte: u8) -> bool {
  (byte as i8) >= -0x40
}

/// Length of the UTF-8 character `lead` begins.
#[inline]
fn utf8_width(lead: u8) -> usize {
  match lead {
    0x00..=0x7F => 1,
    0xC0..=0xDF => 2,
    0xE0..=0xEF => 3,
    _ => 4,
  }
}

fn count_chars(bytes: &[u8]) -> usize {
  bytes.iter().filter(|&&byte| is_char_start(byte)).count()
}

/// A string built by `+` and not yet assembled into one buffer: the
/// `head` string followed by the first `tail_len` bytes of `tail`.
///
/// The tail is shared and only ever grows. Appending to a rope whose
/// slice still ends where the tail does writes straight into it, and
/// the result is a new rope over the longer slice. The rope that was
/// appended to goes on reading its own shorter slice, so the write is
/// invisible to it and to anything holding it. Once something has
/// appended past a rope's end, the next append to that rope starts a
/// fresh tail instead.
///
/// Lengths are 32-bit so the whole thing fits where a `String` sits; a
/// concatenation that would pass `u32::MAX` bytes is copied flat.
#[repr(C)]
struct Rope {
  head: Value,
  tail: Rc<RopeTail>,
  tail_len: u32,
  /// Byte length of the whole string.
  len: u32,
  /// Codepoint count of the whole string, so `length()` never has to
  /// assemble a rope to answer.
  chars: u32,
}

struct RopeTail(std::cell::UnsafeCell<String>);

impl RopeTail {
  /// Room for the first piece and for this many bytes more, so a string
  /// built a character at a time grows its tail in large steps.
  const MIN_CAPACITY: usize = 64;

  fn holding(piece: &str) -> Rc<Self> {
    let mut text = String::with_capacity((piece.len() * 2).max(Self::MIN_CAPACITY));
    text.push_str(piece);
    Rc::new(Self(std::cell::UnsafeCell::new(text)))
  }
}

impl Rope {
  fn tail(&self) -> &String {
    unsafe { &*self.tail.0.get() }
  }

  fn tail_text(&self) -> &str {
    &self.tail()[..self.tail_len as usize]
  }

  /// Whether nothing has appended to the tail past this rope's slice.
  fn owns_tail_end(&self) -> bool {
    self.tail().len() == self.tail_len as usize
  }
}

impl ObjStr {
  pub fn flat(text: String, form: u8) -> Self {
    debug_assert_ne!(form, STR_ROPE);
    Self {
      repr: std::cell::UnsafeCell::new(StrRepr {
        flat: std::mem::ManuallyDrop::new(Flat::new(text)),
      }),
      form: Cell::new(form),
    }
  }

  fn rope(rope: Rope) -> Self {
    Self {
      repr: std::cell::UnsafeCell::new(StrRepr {
        rope: std::mem::ManuallyDrop::new(rope),
      }),
      form: Cell::new(STR_ROPE),
    }
  }

  /// The form flag: see `ObjStr`'s own docs.
  #[inline]
  pub fn form(&self) -> &Cell<u8> {
    &self.form
  }

  #[inline]
  fn is_rope(&self) -> bool {
    self.form.get() == STR_ROPE
  }

  fn rope_parts(&self) -> Option<&Rope> {
    self.is_rope().then(|| unsafe { &*(*self.repr.get()).rope })
  }

  /// The flat half, which must be live.
  #[inline]
  fn flat_parts(&self) -> &Flat {
    debug_assert!(!self.is_rope());
    unsafe { &(*self.repr.get()).flat }
  }

  /// The flat text, which must be live.
  #[inline]
  fn flat_text(&self) -> &String {
    &self.flat_parts().text
  }

  /// The contents, assembling a rope first if this is one. Every read
  /// of a string's text goes through here.
  #[inline]
  pub fn text(&self) -> &str {
    if self.is_rope() {
      self.assemble();
    }
    self.flat_text().as_str()
  }

  /// Codepoint count. A rope keeps its own, so this never assembles one.
  pub fn char_len(&self) -> usize {
    match self.form.get() {
      STR_ROPE => self.rope_parts().map_or(0, |rope| rope.chars as usize),
      ASCII_YES => self.flat_text().len(),
      // The flag is what makes appending to a string `+` produced build
      // a rope, and classifying the text would overwrite it.
      STR_CONCAT => self.flat_text().chars().count(),
      _ => match self.char_index() {
        Some(index) => index.chars,
        None if self.form.get() == ASCII_YES => self.flat_text().len(),
        None => self.flat_text().chars().count(),
      },
    }
  }

  /// Whether every byte is ASCII, so that character offsets are byte
  /// offsets. Worked out the first time anything asks and kept in the
  /// form flag, assembling a rope first if this is one.
  pub fn is_ascii(&self) -> bool {
    match self.form.get() {
      ASCII_YES => true,
      ASCII_NO => false,
      _ => {
        let known = self.text().is_ascii();
        self.form.set(if known { ASCII_YES } else { ASCII_NO });
        known
      },
    }
  }

  /// The character index of a long non-ASCII string, built the first
  /// time it is asked for. ASCII and short strings have none.
  fn char_index(&self) -> Option<&CharIndex> {
    let text = self.text();
    if text.len() < CharIndex::MIN_BYTES || text.len() > u32::MAX as usize || self.is_ascii() {
      return None;
    }

    let flat = self.flat_parts();
    Some(flat.chars.get_or_init(|| Box::new(CharIndex::build(text))))
  }

  /// Byte offset of character `index`: the byte length when `index` is
  /// the character count, and `None` past that.
  pub fn byte_offset(&self, index: usize) -> Option<usize> {
    let text = self.text();
    if self.is_ascii() {
      return (index <= text.len()).then_some(index);
    }

    if let Some(chars) = self.char_index() {
      return (index <= chars.chars).then(|| chars.byte_offset(text, index));
    }

    let mut seen = 0;
    for (offset, _) in text.char_indices() {
      if seen == index {
        return Some(offset);
      }
      seen += 1;
    }
    (seen == index).then_some(text.len())
  }

  /// Character index of byte `offset`, which must start a character or
  /// sit at the end of the text.
  pub fn char_offset(&self, offset: usize) -> usize {
    let text = self.text();
    debug_assert!(text.is_char_boundary(offset));
    if self.is_ascii() {
      return offset;
    }

    match self.char_index() {
      Some(chars) => chars.char_offset(text, offset),
      None => count_chars(&text.as_bytes()[..offset]),
    }
  }

  /// The character at `index`, or `None` past the end.
  pub fn char_at(&self, index: usize) -> Option<char> {
    let offset = self.byte_offset(index)?;
    self.text()[offset..].chars().next()
  }

  /// The characters from `from` up to `to`, which must be in order and
  /// within the string.
  pub fn char_slice(&self, from: usize, to: usize) -> &str {
    debug_assert!(from <= to);
    let text = self.text();
    if self.is_ascii() {
      return &text[from..to];
    }

    let start = self.byte_offset(from).unwrap_or(text.len());
    let end = match self.char_index() {
      Some(_) => self.byte_offset(to).unwrap_or(text.len()),
      None => {
        let rest = &text[start..];
        start
          + rest
            .char_indices()
            .nth(to - from)
            .map_or(rest.len(), |(offset, _)| offset)
      },
    };
    &text[start..end]
  }

  /// Byte length, without assembling a rope.
  fn byte_len(&self) -> usize {
    match self.rope_parts() {
      Some(rope) => rope.len as usize,
      None => self.flat_text().len(),
    }
  }

  /// The head string of a rope, for the collector to mark.
  pub(crate) fn rope_head(&self) -> Option<Value> {
    self.rope_parts().map(|rope| rope.head)
  }

  /// The head string of a rope, for the collector to relocate.
  pub(crate) fn rope_head_mut(&mut self) -> Option<&mut Value> {
    if !self.is_rope() {
      return None;
    }
    Some(unsafe { &mut (*self.repr.get_mut().rope).head })
  }

  /// Joins a rope's pieces into this string's own text, leaving it an
  /// ordinary flat string. The heads it walks through are left as they
  /// are.
  #[cold]
  fn assemble(&self) {
    let rope = unsafe { &*(*self.repr.get()).rope };

    let mut pieces: Vec<&str> = vec![rope.tail_text()];
    let mut head = rope.head;
    let base: &str = loop {
      let Obj::Str(inner) = (unsafe { &*head.as_obj() }) else {
        unreachable!("a rope's head is always a string");
      };
      match inner.rope_parts() {
        Some(parts) => {
          pieces.push(parts.tail_text());
          head = parts.head;
        },
        None => break inner.flat_text().as_str(),
      }
    };

    let mut joined = String::with_capacity(rope.len as usize);
    joined.push_str(base);
    for piece in pieces.iter().rev() {
      joined.push_str(piece);
    }
    debug_assert_eq!(joined.len(), rope.len as usize);
    drop(pieces);

    // SAFETY: the rope is live (the flag says so) and nothing borrows
    // from it past this point; it is dropped in place, then the flat
    // text takes its space.
    unsafe {
      let repr = &mut *self.repr.get();
      std::mem::ManuallyDrop::drop(&mut repr.rope);
      repr.flat = std::mem::ManuallyDrop::new(Flat::new(joined));
    }
    self.form.set(ASCII_UNKNOWN);
  }

  /// Whether dropping this string releases memory of its own.
  fn owns_memory(&self) -> bool {
    self.is_rope() || self.flat_text().capacity() != 0
  }
}

impl Drop for ObjStr {
  fn drop(&mut self) {
    // SAFETY: the flag names the live half of the union.
    unsafe {
      let repr = self.repr.get_mut();
      if self.form.get() == STR_ROPE {
        std::mem::ManuallyDrop::drop(&mut repr.rope);
      } else {
        std::mem::ManuallyDrop::drop(&mut repr.flat);
      }
    }
  }
}

/// Everything a Value's pointer tag can point at.
///
/// `#[repr(C, u8)]`, with an explicit discriminant on every variant;
/// NOT the default (niche-optimized, otherwise-unspecified) Rust enum
/// layout every OTHER enum in this codebase gets to use for free. This
/// costs real precision: the compiler is no longer free to pick
/// whatever layout it likes, and every variant's payload now lives at
/// the SAME fixed byte offset (a C-style tagged union, tag first, then
/// one shared payload region sized/aligned to the largest variant):
/// see `OBJ_TAG_*`/`OBJ_PAYLOAD_OFFSET` in this module, which exist
/// ONLY because this repr makes them sound to write down as fixed
/// numbers. The payoff is that `jit::codegen` can (in a LATER,
/// separate piece of work: see that module's own docs on why this
/// alone isn't sufficient yet) check a Value's actual `Obj` kind and
/// reach into specific variants' payloads directly from generated
/// machine code, with no helper-function call, the same way it already
/// does for `VM::global_slots`.
///
/// Costs nothing extra in practice: a C-tagged-union layout is sized
/// the same way the default Rust layout already would be (tag plus a
/// payload region sized to the largest variant), so this repr doesn't
/// grow every heap object the way it could for an enum with more size
/// variance across variants. Every large-relative-to-the-rest variant
/// is boxed (see `Func`/`Class`/`Module`'s own doc comments) precisely
/// to keep that shared payload region small, since it sets every OTHER
/// variant's size too; re-verify with `size_of::<Obj>()` if a new
/// variant is ever added that's meaningfully larger than the rest.
#[repr(C, u8)]
pub enum Obj {
  /// A string, its form flag, and the pieces of a rope.
  ///
  /// The flag says what is known about the text. `ASCII_UNKNOWN` until
  /// something asks, then `ASCII_YES` or `ASCII_NO`; `STR_CONCAT` for a
  /// flat string `+` produced, which a further `+` turns into a rope;
  /// `STR_ROPE` for a string whose text has not been assembled yet, in
  /// which case the text is empty and the third field holds the pieces.
  ///
  /// Indexing a Zuri string is by codepoint, but the bytes are UTF-8,
  /// so byte offset `i` only holds codepoint `i` when every byte before
  /// it is single-byte. Compiled code needs that fact in constant time
  /// to index a string without a scan, hence caching it here. It is
  /// filled in lazily rather than at allocation, so building a string
  /// by repeated concatenation never scans the intermediate results.
  ///
  /// A string's text is written once: at allocation, or when a rope is
  /// assembled the first time something reads it. Text that has been
  /// read never changes, so the flag cannot go stale and a borrowed
  /// `&str` stays valid for as long as the object does.
  Str(ObjStr) = 0,
  Bytes(RefCell<Vec<u8>>) = 1,
  BigInt(BigInt) = 2,
  /// A dynamically-sized list.
  List(RefCell<ListStorage>) = 3,
  /// A dictionary's storage, held in the object itself like a list's.
  /// `DictStorage` keeps its hash index behind a pointer that stays null
  /// for the small dictionaries most programs make, which is what lets
  /// the rest fit in the slot.
  Dict(RefCell<DictStorage>) = 4,
  /// A function PROTOTYPE; the static, compiled-once result of one
  /// `function` declaration or literal. Shared by every closure ever
  /// created from it; holds no per-call-site state itself.
  Func(Box<ObjFunction>) = 5,
  BoundMethod(ObjBoundMethod) = 6,
  /// A function VALUE at runtime; a prototype plus the specific
  /// upvalues captured at the moment this particular closure was
  /// created. Every callable Value is one of these, even a top-level
  /// function that captures nothing (its `upvalues` is just empty).
  Closure(ObjClosure) = 7,
  /// A captured variable. Starts Open, pointing at a live register in
  /// some still-executing frame; reads/writes through the upvalue and
  /// through the original local are the same memory. Closed when that
  /// frame's register would otherwise become invalid (block exit or
  /// function return): the current value is copied out, and the upvalue
  /// owns it from then on.
  Upvalue(Cell<UpvalueState>) = 8,
  /// A native (Rust-implemented) function; callable through the exact
  /// same Instr::Call path as a Closure, but with no CallFrame, no
  /// register-window setup, and no heap allocation on the call path:
  /// its arguments are a zero-copy slice straight into the caller's own
  /// registers. See vm/natives.rs.
  Native(NativeFunction) = 9,
  /// See `ObjClass`'s own doc comment. Wrapped in a `RefCell` (unlike
  /// every other heap object here, which is immutable-after-creation
  /// except through a `Cell`-wrapped field) because a class's tables
  /// keep growing throughout its own declaration; `RefCell` is the
  /// safe way to do that through the same shared `*const Obj` pointer
  /// every other Value already uses, rather than reaching for unsafe
  /// mutation.
  Class(Box<RefCell<ObjClass>>) = 10,
  Instance(ObjInstance) = 11,
  /// A `lower..upper` range value; valid in either direction (see
  /// Expr::Range's compilation in compiler.rs). Stored as raw f64s, not
  /// Values, specifically so this is a GC leaf: nothing here is ever a
  /// heap pointer, so the mark phase's worklist never needs to descend
  /// into one (see VM::collect_garbage's Obj::Range arm).
  Range {
    lower: f64,
    upper: f64,
    /// Iteration step, defaulting to `1.0`, set via `.step(size)`.
    /// Only consulted by the `@key`/`@value` iterable protocol (see
    /// `builtins::range`); `Instr::MakeRange` always allocates with
    /// the default.
    step: Cell<f64>,
  } = 12,
  /// A `file(...)` object: see `FileHandle`. Boxed: a file handle is
  /// created once per `file(...)` call, not once per value the program
  /// manipulates; same rarity argument as `Module`.
  File(Box<RefCell<FileHandle>>) = 13,
  /// See `ObjModule`'s own doc comment. Boxed like `Func`/`Class` --
  /// `ObjModule` (two `String`s plus a `ModuleNamespace`, itself a
  /// `Vec` and an `FxHashMap`) is the largest variant in this enum,
  /// which sets `Obj`'s size for EVERY variant, including tiny,
  /// extremely common ones like `List`. A module is created once per
  /// imported file, not once per value the program manipulates --
  /// paying one extra pointer indirection on that rare path to shrink
  /// every common allocation is a clear win.
  Module(Box<RefCell<ObjModule>>) = 14,
  /// See `ObjModuleBinding`'s own doc comment. Boxed: created once per
  /// `import` site, not once per value the program manipulates; same
  /// rarity argument as `Module`.
  ModuleBinding(Box<ObjModuleBinding>) = 15,
  /// See `ObjPtr`'s own doc comment.
  Ptr(RefCell<ObjPtr>) = 16,
}

/// Fixed numeric tags matching `Obj`'s own explicit discriminants one
/// for one; kept as named constants (rather than requiring every
/// caller to write the literal number) so `jit::codegen`'s later
/// dereference-and-compare fast paths read as "is this an Instance"
/// instead of "does this byte equal 11". A `#[test]` below cross-checks
/// every one of these against the enum definition itself, so a
/// constant silently drifting out of sync with an edited discriminant
/// is a hard test failure, not a subtle miscompile.
pub const OBJ_TAG_STR: u8 = 0;
pub const OBJ_TAG_BYTES: u8 = 1;
pub const OBJ_TAG_BIGINT: u8 = 2;
pub const OBJ_TAG_LIST: u8 = 3;
pub const OBJ_TAG_DICT: u8 = 4;
pub const OBJ_TAG_FUNC: u8 = 5;
pub const OBJ_TAG_BOUND_METHOD: u8 = 6;
pub const OBJ_TAG_CLOSURE: u8 = 7;
pub const OBJ_TAG_UPVALUE: u8 = 8;
pub const OBJ_TAG_NATIVE: u8 = 9;
pub const OBJ_TAG_CLASS: u8 = 10;
pub const OBJ_TAG_INSTANCE: u8 = 11;
pub const OBJ_TAG_RANGE: u8 = 12;
pub const OBJ_TAG_FILE: u8 = 13;
pub const OBJ_TAG_MODULE: u8 = 14;
pub const OBJ_TAG_MODULE_BINDING: u8 = 15;
pub const OBJ_TAG_PTR: u8 = 16;

impl Obj {
  /// Reads the tag byte directly rather than matching; exists so a
  /// test can cross-check it against `OBJ_TAG_*` (and so any FUTURE
  /// Rust-side code that wants the numeric tag doesn't need to
  /// duplicate a 17-arm match). NOT what `jit::codegen`'s eventual fast
  /// path will use; that reads the SAME byte directly out of raw
  /// memory at a compile-time-baked offset, with no function call at
  /// all; this exists purely for verification from safe Rust.
  #[inline]
  pub fn tag(&self) -> u8 {
    // SAFETY: `#[repr(C, u8)]` guarantees the discriminant is stored
    // as a `u8` at the very start of the type.
    unsafe { *(self as *const Obj as *const u8) }
  }

  /// A flat string holding `text`.
  pub fn string(text: String) -> Obj {
    Obj::Str(ObjStr::flat(text, ASCII_UNKNOWN))
  }

  /// The contents of a string object, assembling a rope first if it is
  /// one.
  #[inline]
  pub fn str_text(&self) -> &str {
    let Obj::Str(string) = self else {
      unreachable!("str_text() called on a non-string object");
    };
    string.text()
  }

  /// Codepoint count of a string object; never assembles a rope.
  pub fn str_char_len(&self) -> usize {
    let Obj::Str(string) = self else {
      unreachable!("str_char_len() called on a non-string object");
    };
    string.char_len()
  }
}

/// Byte offset from an `Obj`'s own address to where its payload
/// actually starts; the same for EVERY variant, since `#[repr(C,
/// u8)]` lays every variant's payload at one shared, tag-sized-and-
/// aligned offset (a C-style tagged union), never a per-variant one.
///
/// Deliberately NOT a hand-derived constant (e.g. "1 byte tag, rounded
/// up to 8-byte alignment"). `std::mem::offset_of!` has no way to name
/// a field inside an enum variant's payload, so instead of asserting
/// what the layout SHOULD be, this measures what it ACTUALLY is: builds
/// one real `Obj::Instance`, matches it back apart to get a genuine
/// `&ObjInstance` pointer, and takes the byte difference from the
/// enclosing `Obj`'s own address; the same technique
/// `obj_repr_tests`/`field_storage_tests` already use to verify claims
/// about this repr instead of trusting them. Computed once and cached,
/// since it never changes at runtime (the layout is fixed at compile
/// time; only the observation of it happens lazily here); every JIT
/// compile that needs it (see `jit::codegen`'s field-access fast path)
/// reads the same cached value.
pub fn obj_payload_offset() -> usize {
  static OFFSET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
  *OFFSET.get_or_init(|| {
    let probe = Obj::Instance(ObjInstance {
      class: Value::nil(),
      fields: FieldStorage::new(0),
    });
    let obj_addr = &probe as *const Obj as usize;
    let payload_addr = match &probe {
      Obj::Instance(inst) => inst as *const ObjInstance as usize,
      _ => unreachable!(),
    };
    payload_addr - obj_addr
  })
}

/// The two byte offsets compiled code follows from a `*const Obj` known
/// to be `Obj::Class` to its `ObjClass::display`: first to the boxed
/// class's address, then from that address to entry 0 of the display.
/// `RefCell` promises nothing about where it keeps its value, so like
/// `obj_payload_offset` this is observed on a probe rather than assumed.
pub fn obj_class_display_offsets() -> (usize, usize) {
  static OFFSETS: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();
  *OFFSETS.get_or_init(|| {
    let probe = Obj::Class(Box::new(RefCell::new(ObjClass {
      name: String::new(),
      superclass: None,
      methods: FxHashMap::default(),
      field_slots: FxHashMap::default(),
      field_count: 0,
      own_field_initializer: None,
      own_defaults: Vec::new(),
      defaults: Vec::new(),
      runs_initializers: false,
      constructor: None,
      static_slots: FxHashMap::default(),
      statics: Vec::new(),
      globals_module: None,
      display: Default::default(),
      subclassed: Default::default(),
      finalized: Default::default(),
    })));
    let obj_addr = &probe as *const Obj as usize;
    let Obj::Class(boxed) = &probe else {
      unreachable!()
    };
    let box_offset = boxed as *const Box<RefCell<ObjClass>> as usize - obj_addr;
    let cell_addr = &**boxed as *const RefCell<ObjClass> as usize;
    let display = unsafe { &(*boxed.as_ptr()).display } as *const _ as usize - cell_addr;
    (box_offset, display)
  })
}

/// Byte offset from a `*const Obj` known (via `obj_tag`) to be
/// `Obj::Instance` to that instance's `fields` slice base pointer;
/// `obj_payload_offset()` (tag -> `ObjInstance` start) plus
/// `ObjInstance`/`FieldStorage`'s own `#[repr(C)]`-guaranteed field
/// offsets, unlike `obj_payload_offset()` itself these don't need a
/// runtime probe: `ObjInstance`/`FieldStorage` are plain `#[repr(C)]`
/// structs (not a tagged union), so `offset_of!` on them is already a
/// real compile-time constant. Consumed by `jit::codegen`'s
/// self-field-access fast path to reach a proven-safe field directly,
/// with no `zuri_jit_get_field`/`zuri_jit_set_field` call at all.
pub fn obj_instance_fields_ptr_offset() -> usize {
  obj_payload_offset()
    + std::mem::offset_of!(ObjInstance, fields)
    + std::mem::offset_of!(FieldStorage, ptr)
}

/// Byte offset from a `*const Obj` known (via `obj_tag`) to be
/// `Obj::Instance` to that instance's own `class` field; same
/// reasoning as `obj_instance_fields_ptr_offset`, just one field over.
/// Consumed by `jit::codegen`'s self-invoke fast path
/// (`emit_self_invoke`) to read a receiver's class directly for its
/// own guard, with no `zuri_jit_invoke_prepare` call at all on the
/// guard check itself.
pub fn obj_instance_fields_offset() -> usize {
  obj_payload_offset()
    + std::mem::offset_of!(ObjInstance, fields)
    + std::mem::offset_of!(FieldStorage, ptr)
}

/// Where an instance's field count sits, as a `u32`, with the
/// `borrowed` flag in the byte after it. Compiled code writes the two
/// together when it allocates an instance inline.
pub fn obj_instance_fields_len_offset() -> usize {
  obj_payload_offset()
    + std::mem::offset_of!(ObjInstance, fields)
    + std::mem::offset_of!(FieldStorage, len)
}

pub fn obj_instance_fields_inline_offset() -> usize {
  obj_payload_offset()
    + std::mem::offset_of!(ObjInstance, fields)
    + std::mem::offset_of!(FieldStorage, inline)
}

pub fn obj_instance_class_offset() -> usize {
  obj_payload_offset() + std::mem::offset_of!(ObjInstance, class)
}

#[cfg(test)]
mod obj_repr_tests {
  use super::*;

  /// Confirms `Cell<Option<EntryFn>>` (a function pointer, which can
  /// never validly be null) actually gets Rust's documented null-
  /// pointer niche optimization; i.e. is exactly pointer-sized, no
  /// separate discriminant byte; which is the entire soundness
  /// argument behind `obj_function_jit_entry_offset()` reading it as a
  /// plain `u64` from generated code. A future Rust version changing
  /// this (extremely unlikely, since it's a documented guarantee, not
  /// an incidental optimization) would fail this loudly instead of
  /// silently misreading the tag as part of the pointer.
  #[test]
  fn entry_fn_option_is_pointer_sized() {
    assert_eq!(
      std::mem::size_of::<Cell<Option<crate::jit::EntryFn>>>(),
      std::mem::size_of::<usize>()
    );
    let empty: Cell<Option<crate::jit::EntryFn>> = Cell::new(None);
    let empty_bits = unsafe { *(&empty as *const _ as *const u64) };
    assert_eq!(empty_bits, 0);
  }

  /// Cross-checks every `OBJ_TAG_*` constant against the enum's own
  /// explicit discriminants, via `Obj::tag()` on one real instance of
  /// each variant; catches the failure mode this whole scheme exists
  /// to avoid: a constant silently drifting out of sync after someone
  /// edits `= N` on a variant without updating the matching constant.
  #[test]
  fn tags_match_discriminants() {
    assert_eq!(Obj::string(String::new()).tag(), OBJ_TAG_STR);
    assert_eq!(Obj::Bytes(RefCell::new(Vec::new())).tag(), OBJ_TAG_BYTES);
    assert_eq!(Obj::BigInt(BigInt::from(0)).tag(), OBJ_TAG_BIGINT);
    assert_eq!(
      Obj::List(RefCell::new(ListStorage::new())).tag(),
      OBJ_TAG_LIST
    );
    assert_eq!(
      Obj::Dict(RefCell::new(DictStorage::new())).tag(),
      OBJ_TAG_DICT
    );
    assert_eq!(
      Obj::Range {
        lower: 0.0,
        upper: 0.0,
        step: Cell::new(1.0),
      }
      .tag(),
      OBJ_TAG_RANGE
    );
  }

  /// Confirms the memory-cost claim in `Obj`'s own doc comment stays
  /// true; fails loudly (rather than silently regressing every heap
  /// object's size) if a future variant grows past what
  /// `RefCell<ListStorage>` (the largest currently-unboxed variant)
  /// costs today.
  #[test]
  fn size_unchanged_from_baseline() {
    assert_eq!(std::mem::size_of::<Obj>(), 48);
    assert_eq!(std::mem::size_of::<GcBox>(), 64);
  }

  /// A program loads thousands of functions that never run, so what each
  /// costs before its first call is what most of a large program costs.
  #[test]
  fn a_function_that_never_ran_has_no_jit_tables() {
    let info = JitInfo::new(500);
    assert!(info.global_slot_cache.cells.get().is_none());
    assert!(info.module_members.get().is_none());

    assert_eq!(info.global_slot_cache.len(), 500);
    assert_eq!(info.global_slot_cache[499].get(), -1);
    info
      .module_members
      .borrow_mut()
      .insert(3, (Value::nil(), 7));
    assert_eq!(info.module_members.get().map(|held| held.len()), Some(1));
  }

  /// `obj_payload_offset()` measures where `Obj::Instance`'s payload
  /// starts; this checks a SECOND, independently-constructed
  /// `Obj::Instance` lands its `class`/`fields` at exactly
  /// `obj_payload_offset() + offset_of!(ObjInstance, ...)` from the
  /// ENCLOSING `Obj`'s own address; i.e. that the measurement isn't
  /// somehow specific to the one probe value used to compute it.
  #[test]
  fn payload_offset_matches_real_instance_fields() {
    let offset = obj_payload_offset();
    let obj = Obj::Instance(ObjInstance {
      class: Value::number(123.0),
      fields: FieldStorage::new(2),
    });
    let obj_addr = &obj as *const Obj as usize;
    let class_offset = offset + std::mem::offset_of!(ObjInstance, class);
    let fields_offset = offset + std::mem::offset_of!(ObjInstance, fields);
    let class_ptr = (obj_addr + class_offset) as *const Value;
    let fields_ptr = (obj_addr + fields_offset) as *const FieldStorage;
    unsafe {
      assert_eq!((*class_ptr).as_number(), 123.0);
      assert_eq!((&*fields_ptr).len(), 2);
    }
  }

  /// Cross-checks `UPVALUE_STATE_TAG_*` against `UpvalueState`'s own
  /// explicit discriminants; same failure mode `tags_match_discriminants`
  /// guards against, one type over.
  #[test]
  fn upvalue_state_tags_match_discriminants() {
    assert_eq!(UpvalueState::Open(0).tag(), UPVALUE_STATE_TAG_OPEN);
    assert_eq!(
      UpvalueState::Closed(Value::nil()).tag(),
      UPVALUE_STATE_TAG_CLOSED
    );
  }

  /// Confirms `obj_upvalue_state_tag_offset()`/
  /// `obj_upvalue_state_payload_offset()` land where a real
  /// `Obj::Upvalue(Cell<UpvalueState>)` actually puts its tag and
  /// payload for BOTH variants; `jit::codegen`'s inline `GetUpval`/
  /// `SetUpval` fast path reads either through these same two offsets,
  /// branching only on the tag byte.
  #[test]
  fn upvalue_state_offsets_match_real_obj() {
    let closed = Obj::Upvalue(Cell::new(UpvalueState::Closed(Value::number(42.0))));
    let closed_addr = &closed as *const Obj as usize;
    let tag_ptr = (closed_addr + obj_upvalue_state_tag_offset()) as *const u8;
    let payload_ptr = (closed_addr + obj_upvalue_state_payload_offset()) as *const Value;
    unsafe {
      assert_eq!(*tag_ptr, UPVALUE_STATE_TAG_CLOSED);
      assert_eq!((*payload_ptr).as_number(), 42.0);
    }

    let open = Obj::Upvalue(Cell::new(UpvalueState::Open(7)));
    let open_addr = &open as *const Obj as usize;
    let tag_ptr = (open_addr + obj_upvalue_state_tag_offset()) as *const u8;
    let payload_ptr = (open_addr + obj_upvalue_state_payload_offset()) as *const usize;
    unsafe {
      assert_eq!(*tag_ptr, UPVALUE_STATE_TAG_OPEN);
      assert_eq!(*payload_ptr, 7);
    }
  }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UpvalueDescriptor {
  /// Capture the immediately enclosing function's local register `n`.
  Local(u8),
  /// Capture the immediately enclosing function's OWN upvalue `n` --
  /// used when a function captures a variable from an outer scope that
  /// isn't its *direct* parent (the variable passes through, unchanged,
  /// via the intermediate function's own upvalue list).
  Upvalue(u8),
}

/// `#[repr(C, u8)]` for the same reason `Obj` itself is: a C-style
/// tagged union puts BOTH variants' payload at one shared, fixed byte
/// offset from this type's own address (each is one 8-byte word;
/// `usize` and `Value` are the same size), which is what lets
/// `jit::codegen`'s inline `GetUpval`/`SetUpval` fast path
/// (`emit_upvalue_obj_ptr` and friends) read or write EITHER an open
/// register index or a closed-over `Value` directly through a raw
/// `Cell<UpvalueState>` pointer, no helper call for either case.
#[derive(Clone, Copy)]
#[repr(C, u8)]
pub enum UpvalueState {
  /// Points at an absolute index into `VM::registers` (i.e. already
  /// includes some frame's `base`).
  Open(usize) = 0,
  Closed(Value) = 1,
}

pub const UPVALUE_STATE_TAG_OPEN: u8 = 0;
pub const UPVALUE_STATE_TAG_CLOSED: u8 = 1;

impl UpvalueState {
  /// Reads the tag byte directly: see `Obj::tag()`'s identical
  /// reasoning; exists for verification, not for `jit::codegen` to call.
  #[inline]
  pub fn tag(&self) -> u8 {
    // SAFETY: `#[repr(C, u8)]` guarantees the discriminant is stored
    // as a `u8` at the very start of the type.
    unsafe { *(self as *const UpvalueState as *const u8) }
  }
}

/// Byte offset from a `Cell<UpvalueState>`'s (or a bare `UpvalueState`'s
///; `Cell<T>` shares `T`'s layout) own address to where its payload
/// word lives; the SAME offset for `Open`'s `usize` and `Closed`'s
/// `Value`, since a C-style tagged union gives every variant one shared
/// payload region (see `UpvalueState`'s own docs). Measured the same
/// runtime-probe way `obj_payload_offset()` is, for the same reason:
/// `offset_of!` can't name a field inside an enum variant. Probed via
/// `Closed` specifically, but `upvalue_state_offsets_match_real_obj`
/// (below) confirms `Open` lands at the identical offset.
pub fn upvalue_state_payload_offset() -> usize {
  static OFFSET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
  *OFFSET.get_or_init(|| {
    let probe = UpvalueState::Closed(Value::nil());
    let base = &probe as *const UpvalueState as usize;
    let payload = match &probe {
      UpvalueState::Closed(v) => v as *const Value as usize,
      UpvalueState::Open(_) => unreachable!(),
    };
    payload - base
  })
}

/// Byte offset from a `*const Obj` known (via `obj_tag`) to be
/// `Obj::Upvalue` to its `UpvalueState` tag byte; always
/// `obj_payload_offset()` itself, since the `Cell<UpvalueState>` payload
/// starts there and a `UpvalueState`'s own tag sits at ITS offset 0.
/// Named separately from `obj_payload_offset()` purely so call sites
/// read as what they mean.
pub fn obj_upvalue_state_tag_offset() -> usize {
  obj_payload_offset()
}

/// Byte offset from a `*const Obj` known to be `Obj::Upvalue` to its
/// payload word; an open register index OR a closed-over `Value`,
/// whichever the tag byte at `obj_upvalue_state_tag_offset()` says this
/// particular instance holds. Consulted by `jit::codegen`'s inline
/// `GetUpval`/`SetUpval` fast path only after that tag check.
pub fn obj_upvalue_state_payload_offset() -> usize {
  obj_payload_offset() + upvalue_state_payload_offset()
}

pub struct ObjFunction {
  pub name: String,
  pub variadic: bool,
  pub chunk: Chunk,

  /// Total declared parameter count, INCLUDING the variadic parameter
  /// itself if `variadic` is set.
  pub arity: u8,

  /// How many registers this function's window needs. The caller reserves
  /// this many registers starting at the call's `first_arg` register.
  pub num_registers: u8,

  /// Static, compile-time list of what this function's own upvalues
  /// need to capture from ITS enclosing function, in order. Every time
  /// a closure is created from this prototype (`Instr::Closure`), the
  /// VM walks this list once to build that instance's actual upvalues.
  pub upvalues: Vec<UpvalueDescriptor>,

  /// True for a method (instance OR static) compiled via
  /// `Compiler::compile_method_prototype`; register 0 of its frame is
  /// reserved for an implicit receiver even when unused (a static
  /// method's own body never reads it), which is what lets the fused
  /// Invoke/InvokeSuper instructions use one uniform calling convention
  /// regardless of what a receiver expression turns out to be at
  /// runtime. `GetField` consults this flag to decide whether a
  /// class-level (static) closure fetched as a bare value needs
  /// wrapping in an `ObjBoundMethod` with a dummy nil receiver, so that
  /// register still gets filled when it's later called as a plain
  /// value. Ordinary functions/closures/anonymous functions leave this
  /// false.
  pub is_method: bool,

  /// The name of the class this method was declared inside, if any --
  /// `None` for every ordinary function/closure/anonymous function,
  /// and for a method compiled outside a NAMED top-level class
  /// declaration (this project doesn't have those today, but nothing
  /// stops a future local/nested class from producing one). A NAME,
  /// not a `*const ObjClass`, because the class object itself doesn't
  /// exist yet at compile time; it's built at RUNTIME when the
  /// `class Foo { ... }` declaration statement actually executes (see
  /// `Instr::MakeClass`/`FinalizeClass`). Resolving this to the real,
  /// live `ObjClass` (to inspect its `field_slots`/`methods` for a
  /// name collision: see `jit::escape`'s GetField-safety docs) is
  /// the JIT compiler's own job, done once at JIT-compile time (main-
  /// thread, real VM access available) by looking up the CURRENT
  /// global bound to this name; sound because Zuri classes are
  /// immutable after construction (NOTES.md: "new fields and methods
  /// cannot be added at runtime"), so whatever `field_slots`/`methods`
  /// that lookup finds are permanent facts, not a one-shot snapshot
  /// that could go stale.
  pub owning_class_name: Option<String>,

  /// The file this function was compiled from, shared (via `Rc`, not
  /// cloned) by every function compiled in the same `Compiler` run --
  /// see `Compiler::new`. Read per-frame by `VM::build_stacktrace`,
  /// which is what lets a trace correctly attribute each frame to its
  /// OWN file.
  pub source_path: Rc<str>,

  /// Which module's global namespace this function's own
  /// `GetGlobal`/`SetGlobal`/`AssignGlobal` instructions resolve
  /// against. `None` means the VM's shared ROOT table; the main
  /// script and the REPL, exactly the pre-module-system behavior, so
  /// every existing non-module program is completely unaffected. Set
  /// once, uniformly, for every function a `Compiler` instance
  /// produces, via `Compiler::set_current_module`: see
  /// `vm::modules::run_module_source`.
  pub globals_module: Option<Value>,

  /// Tiering/JIT state for this prototype: see `crate::jit`. Lives
  /// here (not on `ObjClosure`) because every closure created from the
  /// same prototype shares the same compiled machine code; a closure
  /// only contributes its own upvalues on top.
  pub jit: JitInfo,
}

impl ObjFunction {
  /// `Class.method` for anything that belongs to a class, the plain
  /// name for everything else. Worth the formatting: a JIT log line
  /// naming `@new` could mean any constructor the program has loaded,
  /// and a program of any size has plenty.
  pub fn display_name(&self) -> Cow<'_, str> {
    match &self.owning_class_name {
      Some(class) => Cow::Owned(format!("{class}.{}", self.name)),
      None => Cow::Borrowed(&self.name),
    }
  }
}

/// Bookkeeping that few functions ever need. It takes the room of one
/// pointer until it is first borrowed. Only the VM's own thread uses it.
pub struct Rare<T>(std::cell::OnceCell<Box<RefCell<T>>>);

impl<T: Default> Default for Rare<T> {
  fn default() -> Self {
    Rare(std::cell::OnceCell::new())
  }
}

impl<T: Default> Rare<T> {
  pub fn borrow(&self) -> std::cell::Ref<'_, T> {
    self.0.get_or_init(Box::default).borrow()
  }

  pub fn borrow_mut(&self) -> std::cell::RefMut<'_, T> {
    self.0.get_or_init(Box::default).borrow_mut()
  }

  /// Like `borrow`, or `None` if nothing has been borrowed yet, for a
  /// caller that visits every function and must not allocate for each.
  pub fn get(&self) -> Option<std::cell::Ref<'_, T>> {
    self.0.get().map(|held| held.borrow())
  }

  pub fn get_mut(&mut self) -> Option<&mut T> {
    self.0.get_mut().map(|held| held.get_mut())
  }
}

/// The cells of `JitInfo::global_slot_cache`, one per instruction. They
/// are made the first time something reads or writes one, so a function
/// that never gets warm has none. They never move after that, since
/// compiled code holds their address. A compiler thread can be the first
/// to need them, which is why this is a `OnceLock`.
pub struct SlotCache {
  cells: std::sync::OnceLock<Box<[Cell<i64>]>>,
  len: u32,
}

impl SlotCache {
  pub fn new(len: usize) -> Self {
    SlotCache {
      cells: std::sync::OnceLock::new(),
      len: len as u32,
    }
  }
}

impl std::ops::Deref for SlotCache {
  type Target = [Cell<i64>];

  fn deref(&self) -> &[Cell<i64>] {
    self
      .cells
      .get_or_init(|| vec![Cell::new(-1i64); self.len as usize].into_boxed_slice())
  }
}

/// Per-function tiering state consulted by both the interpreter (to
/// decide when to compile, and whether a call/loop should route into
/// already-compiled code) and the JIT compiler itself (see
/// `crate::jit::codegen`). Every field here uses interior mutability
/// because `ObjFunction` is reached only through a shared `*const
/// ObjFunction` / `&ObjFunction` for its whole life; exactly like
/// `Chunk::global_cache` already does for its own inline cache.
pub struct JitInfo {
  /// Real invocations of this prototype (via `Instr::Call`, `Invoke`,
  /// `call_value`, ...) since the VM started; NOT bytecode
  /// instructions executed. Compared against `call_threshold`.
  pub call_count: Cell<u32>,
  /// This function's own whole-function warmup threshold, precomputed
  /// once at construction time from its bytecode length: see
  /// `crate::jit::warmup::call_threshold`. Larger functions amortize
  /// the fixed cost of compilation over fewer calls, so they warm up
  /// sooner than tiny ones.
  pub call_threshold: u32,
  /// Set once a compilation attempt has run and PRODUCED code; the
  /// single, allocation-free "is this compiled, and if so what do I
  /// call" check consulted on EVERY `Instr::Call`/`Invoke`/... site,
  /// deliberately a bare `Cell` of a `Copy` function pointer rather
  /// than hidden behind a `RefCell<Option<Rc<...>>>`. A borrow-flag
  /// check plus a refcount bump on every single hot call turned out to
  /// cost real, measurable time once call-heavy code (recursive
  /// fibonacci, tree traversal, ...) got compiled; exactly the kind
  /// of code a JIT most needs to win on; so this field is the
  /// leanest thing that can answer "do I have compiled code, and where
  /// is its entry point" with nothing more than a single memory load.
  pub entry: Cell<Option<crate::jit::EntryFn>>,
  /// The bytecode-ip -> osr-id map for this function's own loop
  /// headers, populated at the same time `entry` is. Kept OFF the hot
  /// call path on purpose; unlike `entry`, this is only ever
  /// consulted from `VM::maybe_osr`, itself only reached from a
  /// backward `Instr::Jmp` (cold relative to a call site in
  /// call-dominated code), so the cost of `Rare` doesn't matter here
  /// the way it does for `entry`.
  pub osr_ids: Rare<Option<FxHashMap<usize, i32>>>,
  /// Set once a compilation attempt has run and FAILED, or the
  /// function was found ineligible up front. Sticky: later warm call
  /// sites see this and stop trying, rather than re-attempting a doomed
  /// compilation on every single call.
  pub ineligible: Cell<bool>,
  /// Bytecode positions where this function's compiled code gave up and
  /// handed control back to the interpreter. A speculation that misses
  /// here missed on real input, so the next compilation skips it and
  /// leaves that site on its ordinary inline cache.
  ///
  /// Written only from `VM::resolve_deopt_slow` and read only when a
  /// compile job is built, both on the VM's thread, and those two can
  /// never overlap for one prototype: a deopt means compiled code is
  /// running, which means `entry` is set, which is exactly what stops a
  /// compile from being enqueued. Deopting is a cold path and the set is
  /// empty for almost every function.
  pub deopt_sites: Rare<rustc_hash::FxHashSet<usize>>,
  /// Arithmetic sites where tier 2 bet on integers and lost: the result
  /// overflowed, left the range a double holds exactly, or was a zero
  /// the doubles would have signed. They are built on doubles from then
  /// on, and stay open to every other speculation.
  pub int_misses: Rare<rustc_hash::FxHashSet<usize>>,
  /// How many times compiled code for this prototype has been thrown
  /// away after a deopt. Capped, so a function whose deopts come from
  /// something the next compilation can't avoid settles down instead of
  /// recompiling forever.
  pub invalidations: Cell<u32>,
  /// Set on the last invalidation a function is allowed: compile it
  /// once more with every field-class bet in it dropped, rather than
  /// leaving code that gives up on the same instruction for the rest of
  /// the program's life.
  ///
  /// Site-by-site feedback settles the ordinary cases in one or two
  /// rounds. Reaching the cap means it hasn't, so the remaining choice
  /// is between guessing again and not guessing at all, and code that
  /// runs to completion beats code that bails out every call.
  pub field_speculation_off: Cell<bool>,
  /// Set alongside `field_speculation_off`, and for the same reason:
  /// compile once more without any of the type bets taken from
  /// `Chunk::feedback`.
  pub site_speculation_off: Cell<bool>,
  /// Set once this function, as some class's method, has been replaced
  /// on a class that had it: by a subclass's own method of that name, or
  /// by an extension. Until then it is the method every class inheriting
  /// it resolves the name to.
  pub overridden: Cell<bool>,
  /// Set once an entry's element scan has actually failed, so the next
  /// compilation stops betting on what the parameters' lists hold.
  ///
  /// Without it a bet that is wrong is wrong forever: the scan runs on
  /// every entry, fails on every entry, and sends each call to the
  /// general body, which costs that call every OTHER speculation it
  /// would have had. `numeric_feedback` and friends cannot correct
  /// this on their own; `VM::record_call_feedback` stops sampling the
  /// moment a function is compiled.
  pub elem_speculation_off: Cell<bool>,
  /// Per-loop-header back-edge hit counts, keyed by the bytecode `ip`
  /// the loop's `Instr::Jmp` back-edge targets, each beside the count
  /// that loop triggers on-stack replacement at. The threshold comes
  /// from the loop's own length (`crate::jit::warmup::osr_threshold`),
  /// not the function's: a short loop in a long function does little
  /// per turn, so it has to keep turning for longer before compiling
  /// the whole function is worth it. Consulted only by the back-edge's
  /// own handler in `vm.rs`.
  pub osr_counts: Rare<FxHashMap<usize, (u32, u32)>>,
  /// For an `Instr::Invoke` the interpreter has run on a module, or on a
  /// binding to one, whose member there is a class: the module, and the
  /// slot of that member in its namespace. Compiled code builds the class
  /// straight from the call when the receiver still leads to that slot
  /// and the slot still holds it. The modules are traced by the
  /// collector through the function, so a slot table compiled code
  /// checks against belongs to a module that is still alive.
  pub module_members: Rare<FxHashMap<usize, (Value, u32)>>,
  /// True from the moment a compile job for this function is handed
  /// to the background compiler thread (see `VM::enqueue_or_ready`)
  /// until its result is drained (`VM::drain_jit_results`); prevents
  /// enqueueing a second, redundant compile for the same prototype
  /// while one is already in flight. Main-thread-only, like every
  /// other `JitInfo` field: the background thread never reads or
  /// writes `JitInfo` at all (see `jit::background`'s module docs).
  pub compiling: Cell<bool>,
  /// Argument-type feedback accumulated, via bitwise AND, across EVERY
  /// call recorded by `VM::record_call_feedback` since this function
  /// started warming up; bit `i` survives only if parameter `i` was
  /// observed numeric on every single call seen so far, exactly the
  /// polymorphic-inline-cache pattern of "keep believing the guess
  /// until a call actually contradicts it". Starts at `!0` (every bit
  /// "unfalsified") rather than `0`, so the first real sample fully
  /// determines the mask instead of an empty AND collapsing everything
  /// to non-numeric; `feedback_samples` is what distinguishes "no
  /// evidence yet" from "confirmed by evidence" for a caller that only
  /// has this field to look at. Read at compile-enqueue time instead of
  /// a one-shot single-call sample: see `VM::combined_param_feedback`.
  pub numeric_feedback: Cell<u64>,
  /// Argument-type feedback accumulated across calls for List parameters;
  /// bit `i` is set if parameter `i` was observed to be an `Obj::List`.
  pub list_feedback: Cell<u64>,
  /// Argument-type feedback accumulated across calls for whole-number (Int) parameters;
  /// bit `i` is set if parameter `i` was observed to be a whole number.
  pub int_feedback: Cell<u64>,
  /// Bit `i` is set if parameter `i` was a list whose elements all
  /// looked like whole numbers on every call sampled so far. A hint
  /// only, and deliberately a cheap one: `VM::sample_param_elem_types`
  /// looks at a bounded prefix of each list rather than walking a
  /// million elements on every warm-up call. What makes the bet SOUND
  /// is the full scan `codegen` emits once at entry, which sends a
  /// list that fails it to the general body.
  pub int_list_feedback: Cell<u64>,
  /// `int_list_feedback` widened to any number, fractions included;
  /// what a list of floats gets proven with. Sampled and guarded the
  /// same way.
  pub num_list_feedback: Cell<u64>,
  /// Number of calls that have contributed to `numeric_feedback` so
  /// far. Needed because `numeric_feedback` alone can't distinguish
  /// "every call observed had numeric args" from "no call has been
  /// observed yet"; both read as `!0`.
  pub feedback_samples: Cell<u32>,
  /// Per-`GetGlobal`-instruction inline cache for compiled code ONLY
  /// (the interpreter has its own, separate `Chunk::global_cache` --
  /// see that field's docs): `global_slot_cache[ip]` is the global the
  /// instruction at that bytecode position resolved to, or `-1` if it
  /// has not resolved yet. A slot of the root globals table is held as
  /// itself; a slot of the function's own module is held as
  /// `module_slot_entry(slot)`, below `-1`. Compiled code reads either
  /// kind straight from its table but writes only a root slot itself,
  /// leaving a module's to the helper, which gives the module its write
  /// barrier. `decode_global_entry` reads an entry back. Unlike `Chunk::global_cache`
  /// (a `RefCell<HashMap>`, fine for the interpreter's own Rust-side
  /// lookups but not something generated machine code can probe), this
  /// is a flat, fixed-size array living at a STABLE address for
  /// exactly as long as this `ObjFunction` does (old-generation,
  /// non-moving: see `Heap::alloc_old`'s own docs); safe to bake as
  /// a compile-time-constant base pointer and index straight into with
  /// two Cranelift `load`s and a compare, no helper call at all on a
  /// cache hit. Its length is this function's own bytecode length, since
  /// every valid `ip` is known at construction. The array itself is made
  /// when it is first needed; see `SlotCache`.
  pub global_slot_cache: SlotCache,
  /// How many registers past its frame's base compiled code for this
  /// function uses, when that is more than its own: the registers of
  /// calls built into it. A collection scans this far for a compiled
  /// frame. Only ever raised, since older code may still be running.
  pub frame_registers: Cell<u16>,
  /// Which tier the code in `entry` is from: 0 with no code, then 1 or 2.
  pub tier: Cell<u8>,
  /// The tier-1 code, with its on-stack-replacement ids, kept while tier
  /// 2's code is installed. When tier 2's code is thrown away the
  /// function goes back to this rather than to the interpreter.
  pub baseline: Cell<Option<crate::jit::EntryFn>>,
  pub baseline_osr_ids: Rare<Option<FxHashMap<usize, i32>>>,
  /// Whether the tier-1 code records feedback and counts toward tier-up.
  /// Only the first tier-1 build of a function does; once tier 2 has
  /// declined it, tier 1 builds it again without either.
  pub profiling: Cell<bool>,
  /// Entries and loop turns profiling tier-1 code has made since it was
  /// installed. Compiled code bumps it in place, which is why it is a
  /// plain `Cell` at a fixed address.
  pub tierup_count: Cell<u32>,
  /// Where `tierup_count` asks for tier 2: see
  /// `crate::jit::warmup::tierup_threshold`.
  pub tierup_threshold: u32,
  /// Where tier 2 stands for this function; one of the `TIER2_*`
  /// constants.
  pub tier2: Cell<u8>,
  /// The last young closure of this prototype that a call ran
  /// interpreted instead of entering its compiled code, and how many
  /// times that same closure has been entered since: see
  /// `VM::declines_young_entry`.
  pub young_closure: Cell<u64>,
  pub young_entries: Cell<u32>,
}

/// Tier 2 has not been asked for, or its code was thrown away and the
/// function is profiling again.
pub const TIER2_NONE: u8 = 0;
/// A tier-2 compile is in flight.
pub const TIER2_COMPILING: u8 = 1;
/// Tier 2's code is installed.
pub const TIER2_INSTALLED: u8 = 2;
/// Tier 2 declined the function; it stays in tier 1.
pub const TIER2_DECLINED: u8 = 3;

impl JitInfo {
  pub fn new(code_len: usize) -> JitInfo {
    JitInfo {
      call_count: Cell::new(0),
      call_threshold: crate::jit::warmup::call_threshold(code_len),
      tier: Cell::new(0),
      baseline: Cell::new(None),
      baseline_osr_ids: Rare::default(),
      profiling: Cell::new(false),
      tierup_count: Cell::new(0),
      tierup_threshold: crate::jit::warmup::tierup_threshold(code_len),
      tier2: Cell::new(TIER2_NONE),
      entry: Cell::new(None),
      osr_ids: Rare::default(),
      ineligible: Cell::new(false),
      deopt_sites: Rare::default(),
      int_misses: Rare::default(),
      invalidations: Cell::new(0),
      field_speculation_off: Cell::new(false),
      site_speculation_off: Cell::new(false),
      overridden: Cell::new(false),
      elem_speculation_off: Cell::new(false),
      osr_counts: Rare::default(),
      module_members: Rare::default(),
      compiling: Cell::new(false),
      numeric_feedback: Cell::new(!0u64),
      list_feedback: Cell::new(!0u64),
      int_feedback: Cell::new(!0u64),
      int_list_feedback: Cell::new(!0u64),
      num_list_feedback: Cell::new(!0u64),
      feedback_samples: Cell::new(0),
      global_slot_cache: SlotCache::new(code_len),
      frame_registers: Cell::new(0),
      young_closure: Cell::new(0),
      young_entries: Cell::new(0),
    }
  }
}

/// A method value bound to a specific receiver; produced only when a
/// method is accessed WITHOUT being called immediately (`var f =
/// obj.method`), so it can be stored, passed around, and invoked later
/// on its own. Direct call-site method calls (`obj.method(args)`,
/// `self.method(args)`, `parent.method(args)`) never go through this;
/// they're compiled straight to Invoke/InvokeSuper, which look up and
/// call in one step with no heap allocation. This exists purely for the
/// "method as a first-class value" case.
pub struct ObjBoundMethod {
  pub receiver: Value,
  pub method: Value,
}

/// `#[repr(C)]` for the same reason `ObjInstance` is: `jit::codegen`
/// reads `function` by fixed offset (see
/// `obj_closure_function_offset`), so field order here is part of the
/// generated code's contract rather than an implementation detail.
#[repr(C)]
pub struct ObjClosure {
  /// The prototype this closure was created from, as the tagged `Value`
  /// that points at its `Obj::Func`; not a raw pointer; so the GC's
  /// mark phase can trace it like any other reference and keep the
  /// prototype (and everything in its constant pool) alive for exactly
  /// as long as some closure still needs it.
  pub function: Value,
  /// One entry per `function.upvalues` descriptor, in the same order.
  /// Each Value here points at an `Obj::Upvalue`.
  pub upvalues: SmallVec<[Value; 2]>,
}

/// A module's own global namespace; structurally identical to
/// `VM::global_slots`/`global_names` (a growable slot Vec plus a
/// name->slot map), just scoped to one module instead of the whole
/// VM. This is what gives every module a truly separate set of
/// `def`/`var`/`class` bindings: `Instr::GetGlobal`/`SetGlobal`/
/// `AssignGlobal` resolve against THIS table instead of the VM's root
/// one whenever the currently executing function's
/// `ObjFunction::globals_module` says so (see `vm.rs`).
pub struct ModuleNamespace {
  pub slots: Vec<Cell<Value>>,
  /// Index-aligned with `slots`. `true` (the default for every newly
  /// created slot) means this name is part of the module's own public
  /// surface, reachable via `GetField`/`Invoke` from outside; `false`
  /// means it only exists for this module's OWN code to resolve by
  /// name (see `Instr::GetGlobal`), e.g. a name pulled in by a plain
  /// (non-`@`) wildcard import. Per spec (`NOTES.md`), imports are
  /// local by default and `@` is what actually re-exports them, and a
  /// wildcard import has no compile-time-known name list to turn into
  /// genuine lexical locals the way a plain named import can, so this
  /// bit is the runtime stand-in for that same "not re-exported"
  /// contract.
  pub public: Vec<Cell<bool>>,
  pub names: FxHashMap<String, u32>,
}

impl ModuleNamespace {
  pub fn new() -> Self {
    ModuleNamespace {
      slots: Vec::new(),
      public: Vec::new(),
      names: FxHashMap::default(),
    }
  }

  /// Find-or-create `name`'s slot, growing the table with a fresh
  /// nil-initialized, public-by-default slot the first time this
  /// specific module sees that name; mirrors `VM::get_or_create_global_slot`
  /// exactly.
  pub fn get_or_create_slot(&mut self, name: &str) -> u32 {
    if let Some(&s) = self.names.get(name) {
      return s;
    }
    let s = self.slots.len() as u32;
    self.slots.push(Cell::new(Value::nil()));
    self.public.push(Cell::new(true));
    self.names.insert(name.to_string(), s);
    s
  }

  pub fn get(&self, name: &str) -> Option<Value> {
    self.names.get(name).map(|&s| self.slots[s as usize].get())
  }

  /// Like `get`, but returns `None` for a slot that exists but isn't
  /// part of this module's public surface (see `public` above);
  /// what `GetField`/`Invoke` on a module value from OUTSIDE this
  /// module's own code must use instead of `get`, so a plain wildcard
  /// import's names stay invisible to external dot-access exactly like
  /// a plain named import's already-local bindings are.
  pub fn get_public(&self, name: &str) -> Option<Value> {
    let &s = self.names.get(name)?;
    if !self.public[s as usize].get() {
      return None;
    }
    Some(self.slots[s as usize].get())
  }

  /// The slot `name` lives in, when it is part of the public surface.
  pub fn public_slot(&self, name: &str) -> Option<u32> {
    let &s = self.names.get(name)?;
    self.public[s as usize].get().then_some(s)
  }

  /// Marks an existing slot as not part of this module's public
  /// surface. Called only when a plain (non-`@`) wildcard import
  /// writes an entry; see `public`'s own docs.
  pub fn mark_private(&self, slot: u32) {
    self.public[slot as usize].set(false);
  }

  pub fn set(&mut self, name: &str, v: Value) {
    let s = self.get_or_create_slot(name);
    self.slots[s as usize].set(v);
  }
}

/// A loaded `.zu` file (or package `index.zu`), as produced by
/// `vm::modules::import`. Wrapped in a `RefCell` (like `ObjClass`)
/// because its namespace keeps growing throughout its own top-level
/// execution.
pub struct ObjModule {
  /// Display/error-message name; the file's own stem, or the
  /// enclosing directory's name for a package's `index.zu`. NOT
  /// necessarily the name any particular importer bound it to (see
  /// `ObjModuleBinding`).
  pub name: String,
  /// Canonical, absolute source path; this module's own `__file__`,
  /// and the cache key `vm::modules` dedupes on.
  pub path: String,
  pub namespace: ModuleNamespace,
  /// False for the entire duration this module's own top-level code
  /// is executing; lets a circular import observe a partially
  /// populated module instead of recursing forever: see
  /// `vm::modules::load_from_candidate`.
  pub loaded: bool,
}

/// What `import PATH [as NAME]` (the default, non-selective,
/// non-`{*}` form) actually binds NAME to, instead of the raw
/// `Obj::Module`: see `Instr::MakePromoted`. Promotion has to be
/// resolved PER IMPORT SITE rather than fixed on the module object
/// itself: the exact same cached module can be promoted under
/// different names by different importers (`import jump` promotes to
/// `jump`'s own `jump()`; `import jump as slow` promotes to `slow()`
/// instead, per the "function promotion" docs).
pub struct ObjModuleBinding {
  pub module: Value,
  /// The module member matching this binding's own name, if it
  /// exists AND is callable; what makes `NAME(...)` work directly.
  /// `None` means this binding just forwards `.field` access; calling
  /// it directly is a TypeError.
  pub promoted: Option<Value>,
  /// The LOCAL name this was bound under (NAME, or the last import
  /// path segment); purely for Display / error messages, matching
  /// the documented REPL rendering `<module m at ...>`.
  pub bind_name: String,
}

/// `#[repr(C)]` so `jit::codegen` can read `func` by fixed offset (see
/// `obj_native_func_offset`); field order here is part of the
/// generated code's contract, not an implementation detail.
#[repr(C)]
pub struct NativeFunction {
  pub name: &'static str,
  /// Minimum number of arguments required.
  pub min_arity: u8,
  /// If true, min_arity is a floor ("one or more"); if false, arg count
  /// must equal min_arity exactly.
  pub variadic: bool,
  /// Was this native registered as a method (`builtins::method`/
  /// `method_n`/`method_opt`), i.e. does `VM::call_native` splice an
  /// implicit receiver into `args[0]` before this runs? Free functions
  /// (`natives.rs`) leave this `false`. Consulted ONLY by
  /// `VM::call_native`'s own arity-mismatch message: see that call
  /// site's doc comment for why the count a user sees has to have the
  /// receiver subtracted back out.
  pub is_method: bool,
  pub func: NativeFn,
}

/// A class value: the shared, heap-allocated "shape" every instance of
/// it points back at. Method/field-slot tables are fully merged with
/// the superclass chain once, at declaration time (see `Instr::MakeClass`)
///; so a call site never needs to walk ancestors to find an instance
/// method or a field's slot index, just one hashmap lookup. Statics are
/// the deliberate error: `static_slots`/`statics` hold ONLY this
/// class's own declarations, and a lookup that misses walks `superclass`
/// live (see `lookup_static` in vm.rs); so an inherited static genuinely
/// shares storage with wherever it's actually declared, rather than being
/// copied.
pub struct ObjClass {
  pub name: String,
  pub superclass: Option<Value>,
  /// Own + inherited instance methods, pre-merged (own overrides
  /// inherited of the same name). Also where a self-named method (this
  /// class's constructor, if it declares one) lives: see
  /// `Instr::FinalizeClass`.
  pub methods: FxHashMap<String, Value>,
  /// Name -> slot index for OWN + inherited instance fields, pre-merged
  /// the same way; `field_count` is the total flat layout size every
  /// `ObjInstance.fields` of this class is allocated with.
  pub field_slots: FxHashMap<String, u16>,
  pub field_count: u16,
  /// This class's OWN declared instance fields' initializer (arity 1:
  /// self); None if it declares no instance fields itself. Ancestors'
  /// own initializers are invoked separately (root to leaf) at
  /// construction time: see `VM::instantiate`; so this is
  /// deliberately NOT chained to call the superclass's initializer.
  pub own_field_initializer: Option<Value>,
  /// The literal defaults this class's own field declarations open with
  /// (`var x = 0`), as `(slot, value)` in declaration order. They are
  /// what the field initializer would have written first, so they are
  /// applied where it would have run.
  pub own_defaults: Vec<(u16, Value)>,
  /// Every literal default down this class's line of descent, root
  /// first, at most one per slot. When `runs_initializers` is false an
  /// instance starts out with these and nothing else runs before the
  /// constructor.
  pub defaults: Vec<(u16, Value)>,
  /// Whether this class or an ancestor has a field initializer, code
  /// that computes a default and has to run for every instance. Its
  /// defaults are then applied class by class around those initializers
  /// rather than at allocation, so none of them runs on a field set
  /// earlier than it was declared.
  pub runs_initializers: bool,
  /// Resolved once, when the class is declared (see
  /// `Instr::FinalizeClass`): this class's own same-named method if it
  /// declares one, else inherited from the nearest ancestor that does,
  /// else None (no constructor anywhere in the chain; valid, just
  /// means "run field inits and stop").
  pub constructor: Option<Value>,
  /// Own-only static fields AND static methods, unified in one
  /// namespace (a static method is just a Value that happens to be a
  /// Closure); deliberately not merged with the superclass at
  /// declaration time: see the struct-level doc comment above.
  pub static_slots: FxHashMap<String, u16>,
  pub statics: Vec<Cell<Value>>,
  /// Which globals table the class declaration itself lives in; `None`
  /// for the main script, `Some(module)` otherwise. Exactly
  /// `ObjFunction::globals_module` for whichever function was executing
  /// the `class` declaration; stamped once at `Instr::MakeClass` and
  /// never changed afterward. Every class reaches `Instr::FinalizeClass`
  /// (which already rejects a duplicate name in this same scope), so
  /// this is always resolvable back to a real `(home, name)` pair --
  /// see `modules::isolate_util` for the one consumer that actually
  /// needs it: re-finding a class by name in a freshly-loaded copy of
  /// its own home module when a value crosses an isolate boundary.
  pub globals_module: Option<Value>,
  /// The class's line of descent, as `Value` bits by depth: the root
  /// class at 0, each subclass after it down to this class, and 0 past
  /// that. A class deeper than the display records its first ancestors
  /// only. Compiled code tells whether an instance's class descends from
  /// the class at depth `d` by comparing entry `d` alone. Filled by
  /// `fill_display` once the class has its superclass.
  pub display: [Cell<u64>; CLASS_DISPLAY_DEPTH],
  /// Whether some class has been declared with this one as its
  /// superclass.
  pub subclassed: Cell<bool>,
  /// Set once the declaration is complete, at `Instr::FinalizeClass`. A
  /// method installed after that is an extension's.
  pub finalized: Cell<bool>,
}

/// How many levels of descent `ObjClass::display` records.
pub const CLASS_DISPLAY_DEPTH: usize = 8;

impl ObjClass {
  /// Gives field `slot`, one of this class's own declarations, the
  /// literal default `value`. A nil is left out when nothing before it
  /// can have set the field, since every field starts out nil; an
  /// ancestor's initializer may have, and the nil then has to reset it.
  pub fn set_field_default(&mut self, slot: u16, value: Value) {
    let earlier = self.defaults.iter().position(|&(s, _)| s == slot);
    if value.is_nil() && earlier.is_none() && !self.runs_initializers {
      return;
    }
    self.own_defaults.push((slot, value));
    match earlier {
      Some(i) => self.defaults[i].1 = value,
      None => self.defaults.push((slot, value)),
    }
  }

  /// Fills `display` from the superclass's, with `own`, this class's
  /// bits, at the first depth the superclass leaves free.
  pub fn fill_display(&self, own: u64) {
    let mut depth = 0;
    for cell in &self.display {
      cell.set(0);
    }
    if let Some(superclass) = self.superclass {
      let parent = superclass.as_class();
      parent.subclassed.set(true);
      for (mine, theirs) in self.display.iter().zip(&parent.display) {
        mine.set(theirs.get());
        if theirs.get() != 0 {
          depth += 1;
        }
      }
    }
    if depth < CLASS_DISPLAY_DEPTH {
      self.display[depth].set(own);
    }
  }

  /// This class's depth in `display`, or `None` when it sits deeper
  /// than the display records.
  pub fn display_depth(&self, own: u64) -> Option<usize> {
    self.display.iter().position(|d| d.get() == own)
  }
}

/// A `#[repr(C)]`-guaranteed-layout owning slice of `Cell<Value>`;
/// `ObjInstance`'s own field storage, in place of a plain
/// `Vec<Cell<Value>>`. Exists purely so `jit::codegen`'s field-access
/// fast path (a LATER piece of work: see `Obj`'s own docs on the
/// two-layer plan this is part of) can compute `ptr + slot * 8`
/// directly from generated machine code against a real, documented
/// layout guarantee. `Vec<T>`/`Box<[T]>`'s own internal representation
/// is NOT an official stability guarantee the way a `#[repr(C)]`
/// struct's field layout is; every Rust compiler today happens to lay
/// out a fat pointer as `{data, len}`, but nothing in the language
/// promises that stays true, which is exactly the gap this closes.
///
/// Never resized after construction (see `ObjInstance`'s own docs: a
/// fixed-size, flat, slot-indexed array, sized once at allocation
/// time); so this only ever needs to support "allocate once, read/
/// write elements through `Cell`, free once," never growth.
///
/// Up to `INLINE_FIELDS` cells live in `inline`. Past that, `ptr`
/// names the cells, and they come from one of two places. An instance
/// born in the nursery takes them from the heap's young field arena
/// (`borrowed` is set), which is reset wholesale at every minor
/// collection, so a young instance owns nothing and its death costs
/// nothing. An instance that survives is given a buffer of its own on
/// promotion (`borrowed` clear), freed when it dies.
///
/// Derefs to `[Cell<Value>]` specifically so every existing
/// `.get()`/`.set()`/indexing/`.iter()`/`.iter_mut()`/`.len()` call
/// site (GC marking, field access, `Display`, ...) keeps working
/// completely unchanged; this type is a drop-in replacement for
/// `Vec<Cell<Value>>` at every current use site, not a new API surface
/// callers need to learn.
pub const INLINE_FIELDS: usize = 2;

#[repr(C)]
pub struct FieldStorage {
  ptr: *mut Cell<Value>,
  len: u32,
  /// The cells behind `ptr` belong to the young field arena rather
  /// than to this storage. Sits in what would otherwise be padding, so
  /// the struct stays the size `jit::codegen` expects.
  borrowed: bool,
  inline: [Cell<Value>; INLINE_FIELDS],
}

unsafe impl Send for FieldStorage {}

impl FieldStorage {
  pub fn new(len: usize) -> FieldStorage {
    if len <= INLINE_FIELDS {
      FieldStorage {
        ptr: std::ptr::null_mut(),
        len: len as u32,
        borrowed: false,
        inline: [Cell::new(Value::nil()), Cell::new(Value::nil())],
      }
    } else {
      let boxed: Box<[Cell<Value>]> = vec![Cell::new(Value::nil()); len].into_boxed_slice();
      FieldStorage {
        ptr: Box::into_raw(boxed) as *mut Cell<Value>,
        len: len as u32,
        borrowed: false,
        inline: [Cell::new(Value::nil()), Cell::new(Value::nil())],
      }
    }
  }

  /// Storage whose cells live in the young field arena at `ptr`, which
  /// the caller has already filled with `Value::nil()`.
  ///
  /// # Safety
  ///
  /// `ptr` must name `len` initialized cells that stay valid until the
  /// next minor collection, and `len` must exceed `INLINE_FIELDS`.
  unsafe fn borrowed(ptr: *mut Cell<Value>, len: usize) -> FieldStorage {
    FieldStorage {
      ptr,
      len: len as u32,
      borrowed: true,
      inline: [Cell::new(Value::nil()), Cell::new(Value::nil())],
    }
  }

  /// Does this storage own a buffer that has to be freed or recycled
  /// when the instance dies?
  #[inline]
  pub fn owns_buffer(&self) -> bool {
    !self.ptr.is_null() && !self.borrowed
  }

  /// Are the cells on loan from the young field arena?
  #[inline]
  pub fn is_borrowed(&self) -> bool {
    self.borrowed
  }

  /// Gives up an owned buffer, returning it for the caller to free or
  /// recycle. Borrowed cells are not the storage's to give away, so for
  /// those (and for inline storage) the pointer comes back null.
  pub fn into_raw_parts(self) -> (*mut Cell<Value>, usize) {
    let this = std::mem::ManuallyDrop::new(self);
    if this.borrowed {
      (std::ptr::null_mut(), this.len as usize)
    } else {
      (this.ptr, this.len as usize)
    }
  }

  pub unsafe fn from_raw_parts(ptr: *mut Cell<Value>, len: usize) -> FieldStorage {
    FieldStorage {
      ptr,
      len: len as u32,
      borrowed: false,
      inline: [Cell::new(Value::nil()), Cell::new(Value::nil())],
    }
  }

  #[inline]
  pub fn is_inline(&self) -> bool {
    self.ptr.is_null()
  }

  pub fn as_fields_ptr(&self) -> *const Cell<Value> {
    if self.ptr.is_null() {
      self.inline.as_ptr()
    } else {
      self.ptr
    }
  }

  pub fn as_fields_mut_ptr(&mut self) -> *mut Cell<Value> {
    if self.ptr.is_null() {
      self.inline.as_mut_ptr()
    } else {
      self.ptr
    }
  }
}

impl std::ops::Deref for FieldStorage {
  type Target = [Cell<Value>];
  #[inline(always)]
  fn deref(&self) -> &[Cell<Value>] {
    if self.ptr.is_null() {
      &self.inline[..self.len as usize]
    } else {
      unsafe { std::slice::from_raw_parts(self.ptr, self.len as usize) }
    }
  }
}

impl std::ops::DerefMut for FieldStorage {
  #[inline(always)]
  fn deref_mut(&mut self) -> &mut [Cell<Value>] {
    if self.ptr.is_null() {
      &mut self.inline[..self.len as usize]
    } else {
      unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len as usize) }
    }
  }
}

impl Drop for FieldStorage {
  fn drop(&mut self) {
    if self.owns_buffer() {
      unsafe {
        drop(Box::from_raw(std::slice::from_raw_parts_mut(
          self.ptr,
          self.len as usize,
        )));
      }
    }
  }
}

/// An instance value. `fields` is a fixed-size, flat, slot-indexed
/// array sized to `class.field_count` at allocation time; there is no
/// dynamic/open field set; a name not present in `class.field_slots` is
/// a runtime error (see `Instr::GetField`/`SetField` in vm.rs).
///
/// `#[repr(C)]` for the same reason `Obj` itself is (see that type's
/// own docs); `jit::codegen`'s field-access fast path needs to reach
/// `class`/`fields` at fixed, guaranteed offsets from a raw `*const
/// ObjInstance`, not offsets the compiler is otherwise free to
/// rearrange.
#[repr(C)]
pub struct ObjInstance {
  pub class: Value,
  pub fields: FieldStorage,
}

/// Wrapper around `Value` that implements `Hash`/`Eq` in terms of
/// `same_key` (content-equality for strings/numbers/nil/bool, identity
/// for every other object), since `Value` itself has no `Hash` impl
/// and its raw NaN-boxed bits don't hash/compare consistently on their
/// own. This is what lets `DictStorage::index` be a real `FxHashMap`.
#[derive(Clone, Copy)]
pub struct DictKey(pub Value);

impl PartialEq for DictKey {
  #[inline]
  fn eq(&self, other: &Self) -> bool {
    same_key(self.0, other.0)
  }
}
impl Eq for DictKey {}

/// Whether two keys name the same entry: numbers and strings by value,
/// every other value by identity. `DictKey`'s hash follows the same
/// rule, hashing a string's text and any other object's address, so a
/// dictionary finds the same entry for a key whether it scans its
/// entries or probes its index. Comparing a list or a big number by
/// content here would let two keys the hash keeps apart meet whenever
/// their buckets happened to collide.
#[inline]
fn same_key(a: Value, b: Value) -> bool {
  if a.is_number() && b.is_number() {
    return a.as_number() == b.as_number();
  }
  if a.to_bits() == b.to_bits() {
    return true;
  }
  a.is_string() && b.is_string() && a.as_str() == b.as_str()
}

impl Hash for DictKey {
  fn hash<H: Hasher>(&self, state: &mut H) {
    if self.0.is_number() {
      0u8.hash(state);
      let n = self.0.as_number();
      // Integer keys are the common case: indices, ids, packed codes.
      // Their f64 bit patterns all carry zeroes low down, because the
      // value sits up in the exponent and the top of the mantissa, and
      // FxHash's multiply only carries entropy upward. hashbrown picks
      // its bucket from the low bits, so a table keyed on small
      // integers collapses into a handful of buckets and every lookup
      // walks a long probe chain comparing keys. Hashing the integer
      // value puts the entropy where the table reads it.
      //
      // Equal numbers are the same f64 and so always take the same
      // branch, which is what keeps this consistent with `DictKey`'s
      // `PartialEq`. Non-integral values, NaN and the infinities all
      // fall through to the bits, where they were already fine. The
      // round trip through `i64` is the integer test: it saturates out
      // of range and sends NaN to zero, and neither comes back equal.
      let whole = n as i64;
      if whole as f64 == n {
        whole.hash(state);
      } else {
        n.to_bits().hash(state);
      }
    } else if self.0.is_nil() {
      1u8.hash(state);
    } else if self.0.is_bool() {
      2u8.hash(state);
      self.0.as_bool().hash(state);
    } else if self.0.is_string() {
      3u8.hash(state);
      self.0.as_str().hash(state);
    } else if self.0.is_obj() {
      // Every other heap-backed kind (list, dict, instance, closure,
      // ...) is compared by identity in `same_key`, so hash on that
      // same pointer: two distinct lists with equal contents are two
      // different keys.
      4u8.hash(state);
      (self.0.as_obj() as usize).hash(state);
    } else {
      5u8.hash(state);
    }
  }
}

/// Backing storage for a Dict value. `entries` keeps insertion order
/// (needed for iteration, `@key`/`@value`, and Display) and is the
/// dictionary itself: a small one is searched by scanning it, and only
/// one past `SCANNED` entries builds `index` to find a key by its hash.
/// Most dictionaries a program makes are small records, which this
/// spares a hash table each and the hashing of every key. Every
/// mutation goes through `set`, never touching `entries` directly from
/// outside, which keeps the index in step.
pub struct DictStorage {
  pub entries: Vec<(Value, Value)>,
  index: Option<Box<FxHashMap<DictKey, usize>>>,
}

impl DictStorage {
  /// The most entries found by scanning. Comparing a key against this
  /// many costs less than hashing it, and past it the index keeps a
  /// lookup from growing with the dictionary.
  const SCANNED: usize = 8;

  pub fn new() -> Self {
    DictStorage {
      entries: Vec::new(),
      index: None,
    }
  }

  /// Builds storage from raw pairs, de-duplicating by key (via `set`'s
  /// own last-write-wins rule). Pairs that repeat no key, as a literal
  /// almost never does, become the entries as they are.
  pub fn from_pairs(pairs: Vec<(Value, Value)>) -> Self {
    let distinct = pairs.len() <= Self::SCANNED
      && pairs.iter().enumerate().all(|(i, (key, _))| {
        pairs[..i]
          .iter()
          .all(|(earlier, _)| !same_key(*earlier, *key))
      });

    if distinct {
      return DictStorage {
        entries: pairs,
        index: None,
      };
    }

    let mut storage = DictStorage::new();
    for (k, v) in pairs {
      storage.set(k, v);
    }
    storage
  }

  pub fn len(&self) -> usize {
    self.entries.len()
  }

  pub fn get(&self, key: &Value) -> Option<Value> {
    self.index_of(key).map(|i| self.entries[i].1)
  }

  pub fn set(&mut self, key: Value, value: Value) {
    if let Some(i) = self.index_of(&key) {
      self.entries[i].1 = value;
      return;
    }

    let i = self.entries.len();
    self.entries.push((key, value));
    match &mut self.index {
      Some(index) => {
        index.insert(DictKey(key), i);
      },
      None if self.entries.len() > Self::SCANNED => self.reindex(),
      None => {},
    }
  }

  pub fn index_of(&self, key: &Value) -> Option<usize> {
    match &self.index {
      Some(index) => index.get(&DictKey(*key)).copied(),
      None => self.entries.iter().position(|(k, _)| same_key(*k, *key)),
    }
  }

  /// Rebuilds `index` from scratch against `entries`' CURRENT key
  /// bits. Needed after anything rewrites a key's `Value` in place
  /// without going through `set`; specifically, a minor collection
  /// relocating a reference-type key (`DictKey`'s `Hash` impl hashes
  /// the raw pointer for exactly those, see its own docs), which
  /// changes that key's hash without `index`'s stored bucket knowing
  /// to move with it. See `VM::walk_children_mut`'s `Obj::Dict` case.
  /// A dictionary small enough to scan keeps no index at all.
  pub(crate) fn reindex(&mut self) {
    if self.entries.len() <= Self::SCANNED {
      self.index = None;
      return;
    }

    let index = self.index.get_or_insert_with(Default::default);
    index.clear();
    index.reserve(self.entries.len());
    for (i, (k, _)) in self.entries.iter().enumerate() {
      index.insert(DictKey(*k), i);
    }
  }
}

/// Runtime state behind a `file(...)` object: see `Obj::File`.
/// `handle` is `None` exactly when the file is currently closed
/// (never successfully opened, closed via `.close()`, or auto-closed
/// after a full, unlengthed `.read()`); every method needing real I/O
/// checks this and raises rather than panicking when it's absent.
pub struct FileHandle {
  pub path: String,
  /// The mode string exactly as given to `file(path, mode)` (defaults
  /// to `"r"`), reported back verbatim by `.mode()`.
  pub mode: String,
  /// Was `b` present in `mode`? Decides whether `.read()`/`.gets()`
  /// yield a string or a bytes object.
  pub binary: bool,
  pub handle: Option<File>,
  /// True only for the `io.stdin`/`io.stdout`/`io.stderr` objects
  /// built by `modules::io::std_file`; these wrap a DUPLICATED
  /// standard-stream file descriptor and have no real path on disk to
  /// reopen (`path` is a display-only sentinel like `"<stdout>"`).
  /// `.read()`/`.write()` normally reopen-then-close around each call
  /// (see `builtins::file::do_read`/`do_write`) so a bare `file(...)`
  /// object works as a one-shot convenience call; that reopen would
  /// simply fail for a stream, so this flag makes `.read()`/`.write()`
  /// behave like `.gets()`/`.puts()` instead: use (and keep open)
  /// whatever handle is already there.
  pub is_stream: bool,
  /// The file descriptor this handle stands for, or `-1` when it is
  /// not known.
  ///
  /// For the three standard streams it is the descriptor they are
  /// named by (0, 1, 2), not the private duplicate `modules::io`
  /// actually holds, so anything that cares WHICH stream it has can
  /// just compare the number. `io.capture()` is the current caller;
  /// redirecting stderr, or reading stdin from somewhere else, would
  /// use the same field.
  ///
  /// For an ordinary file it starts at `-1` and `file.number()` fills
  /// it in from the live handle the first time it is asked, on the
  /// platforms that have descriptors at all. `close()` and `open()`
  /// put it back, since the next handle is free to land on a
  /// different descriptor.
  pub fd: i32,
}

/// A type-erased handle to an arbitrary Rust value, letting a native
/// module wrap an external resource; a SQLite connection, a libgd
/// image buffer, a TLS context, a compiled regex, anything; as an
/// ordinary Zuri `Value` that can be stored in variables, lists,
/// dicts, and instance fields, and passed to/from native functions
/// just like any other value.
///
/// Cleanup needs no separate finalizer callback:
/// `value` is a real, owned Rust value, so when this `ObjPtr` is
/// dropped (by `Heap::sweep`, the same as every other dead object)
/// its own `Drop` impl runs; closing a connection, freeing a
/// buffer, whatever the wrapped type does when it goes out of scope
/// in ordinary Rust code.
pub struct ObjPtr {
  /// A short, stable identifier for what's wrapped; e.g.
  /// `"zuri::sql::sqlite3::connection"`, `"zuri::net::TcpStream"`. Checked
  /// by natives via `Value::ptr_type_name()`/`Value::is_ptr_type()`
  /// before downcasting: `Any::downcast` alone matches on `TypeId`,
  /// which is precise but gives an opaque failure mode when a native
  /// is handed the wrong kind of pointer by mistake (e.g. a user
  /// passing a `gd_image` where a db connection was expected) --
  /// checking `type_name` first lets that surface as an ordinary,
  /// readable Zuri `TypeError` instead.
  pub type_name: &'static str,
  /// The wrapped value itself, type-erased. Boxed so `Obj` doesn't
  /// need to know the size of every possible wrapped type up front,
  /// and so it participates in this arena's normal alloc/sweep/drop
  /// lifecycle like everything else.
  ///
  /// `+ Send`, not just `Any`: what makes it sound for
  /// `modules::isolate_util::transfer` to MOVE a wrapped resource
  /// (a socket, a future db connection, ...) to a destination
  /// isolate's own thread: see `ObjPtr::take`. Costs nothing to every
  /// existing user of this type: every native module that currently
  /// wraps something in a `Ptr` already wraps a plain, self-contained
  /// resource with no thread-affinity of its own (no `Rc`/`RefCell`
  /// inside it), so this was already true, just not yet required by
  /// the type system.
  pub value: Box<dyn Any + Send>,
}

impl ObjPtr {
  #[inline]
  pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
    self.value.downcast_ref::<T>()
  }

  #[inline]
  pub fn downcast_mut<T: 'static>(&mut self) -> Option<&mut T> {
    self.value.downcast_mut::<T>()
  }

  /// Takes the wrapped value out, leaving this `Ptr` in the same
  /// "consumed" state a `.finish()`-style operation already leaves
  /// one in elsewhere in this codebase (see e.g. `modules::compress`'s
  /// own use of this exact `mem::replace`-to-`Box::new(())` idiom) --
  /// `type_name`/`downcast_*` reflect nothing useful on this `ObjPtr`
  /// afterward. Used when a resource genuinely MOVES to another
  /// isolate rather than being copied; the one case in the whole
  /// isolate-transfer system where the source side can't stay valid
  /// afterward (see `modules::isolate_util::transfer`'s own docs on
  /// why a `Ptr` is the sole error to "always copy, never share,
  /// source stays valid"). Callers are responsible for also updating
  /// `type_name` if they want `ptr_type_name()` to say something more
  /// specific than "still tagged, but empty"; this only swaps the
  /// payload.
  pub fn take(&mut self) -> Box<dyn Any + Send> {
    std::mem::replace(&mut self.value, Box::new(()))
  }
}

/// Everything a native function body gets handed. `args` is an OWNED
/// copy of the call's arguments, not a borrow into VM::registers; it
/// has to be, because `vm` is a live &mut VM at the same time, and a
/// slice into the VM's own register array would alias with that. This
/// is the real cost of letting natives call back into Zuri code via
/// `vm.call_value(...)`.
///
/// `name` is the SAME string as `NativeFunction::name` this call was
/// dispatched through; carried here specifically so the
/// `enforce_arg_*!` family (see `builtins::enforce`) can generate
/// "'foo' expects ..." messages without every native having to spell
/// its own name out by hand at every call site.
pub struct ZuriContext<'a> {
  pub vm: &'a mut VM,
  pub args: &'a [Value],
  pub name: &'static str,
}

impl<'a> ZuriContext<'a> {
  /// Shorthand for `ctx.vm.heap`, for natives that only need the heap.
  pub fn heap(&mut self) -> &mut Heap {
    &mut self.vm.heap
  }
}

/// A plain fn pointer, not a boxed closure. Takes &mut Heap (not &mut VM)
/// specifically so it can be called while a slice of VM::registers is
/// still borrowed: see the disjoint-field-borrow note in Instr::Call.
pub type NativeFn = fn(&mut ZuriContext) -> Result<Value, String>;

/// Which generation a `GcBox` currently belongs to. Every object is
/// born `Young`, living in the nursery; the first time it survives a
/// minor collection, it's promoted; copied for real into old-
/// generation chunk storage (see `Heap::forward_or_promote`), never
/// moved again after that.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Generation {
  Young = 0,
  Old = 1,
}

/// `Generation::Old`'s own discriminant, as the raw byte a
/// `#[repr(u8)]` enum actually stores; what `jit::codegen`'s inlined
/// write barrier compares the byte it loads from `GcBox::generation`
/// against, with no way to name the Rust enum itself. Cross-checked
/// against the real discriminant by `gcbox_layout_tests`.
pub const GENERATION_OLD_BYTE: u8 = 1;

thread_local! {
  /// Head of the remembered set; every `Old` object that's been
  /// mutated since the last collection, threaded through
  /// `GcBox::list_next` (see that field's docs). A minor collection
  /// treats each of these as an extra root (specifically: walks its
  /// children looking for young objects to keep alive), since an old
  /// object mutated after its last full scan is the only way an
  /// old->young pointer can exist: see `write_barrier`.
  ///
  /// Thread-local rather than a `Heap` field because several of this
  /// GC's mutation choke points (`Value::list_set`, `Value::dict_set`,
  /// `ModuleNamespace::set`, ...) only ever have a bare `*const Obj` in
  /// hand, never a `&Heap`; there's only ever one `VM`/`Heap`
  /// instantiated per process (confirmed: `VM::new` has exactly one
  /// call site, in `bin/zuri.rs`), so a thread-local is sound and
  /// avoids threading a `&Heap` through every one of those call sites.
  static REMEMBERED_HEAD: Cell<*const GcBox> = const { Cell::new(std::ptr::null()) };
}

/// Write barrier; call after mutating any field of an ALREADY-LIVE
/// heap object (never needed for a value being written at
/// construction time, since a just-allocated object is always Young
/// by construction and Young objects are always fully rescanned by
/// the very next minor collection regardless).
///
/// Deliberately coarse: it doesn't inspect what was actually written,
/// only whether `container` itself is `Old`. Any mutation of an old
/// object; regardless of whether the new value happens to be a
/// young pointer, an old pointer, or not a pointer at all; adds it
/// to the remembered set (idempotently; `remembered` guards against
/// queuing the same box twice before the next collection drains it).
/// A field-precise barrier would need to know the specific value being
/// written at every call site and reason correctly about its
/// generation; this coarse version only ever needs the one pointer
/// already at hand, which is what makes it tractable to get right at
/// every one of the many mutation sites in the interpreter, natives,
/// and JIT runtime helpers. The cost of the extra conservatism is
/// bounded and small: mutation of an already-old object is rare
/// relative to allocation in the workloads this collector targets
/// (tree/graph builders that construct once and rarely mutate after),
/// and a stale remembered entry only costs a few wasted pointer reads
/// during the next minor collection, never a correctness problem.
pub(crate) fn write_barrier(container: *const Obj) {
  let gcbox = unsafe { &*Heap::gcbox_of(container) };
  if gcbox.generation.get() == Generation::Old && !gcbox.remembered.get() {
    gcbox.remembered.set(true);
    REMEMBERED_HEAD.with(|head| {
      gcbox.list_next.set(head.get());
      head.set(gcbox as *const GcBox);
    });
  }
}

/// Byte offset from a `*const Obj` BACK to its owning `GcBox`'s
/// `generation` byte; negative, since the `obj` payload is the last
/// field of the header (see `GcBox`'s own deliberate field ordering).
///
/// Exists so `jit::codegen` can inline `write_barrier`'s own guard
/// (`generation == Old && !remembered`) as two byte loads and a branch,
/// instead of paying a real call on every single field write; the
/// overwhelmingly common answer at a hot mutation site is "no barrier
/// needed" (either the object is still young, or it's old and was
/// already remembered earlier this cycle), and that answer costs
/// nothing to reach inline. Only the rare true case calls out to
/// `jit::runtime::zuri_jit_write_barrier`, which just re-runs the real
/// `write_barrier` in full.
///
/// Derived from `offset_of!` rather than hand-written, and
/// cross-checked against a real allocation by `gcbox_layout_tests`, for
/// exactly the reason `obj_payload_offset` measures instead of
/// asserting: a future reordering of `GcBox`'s fields must not silently
/// turn generated code into a wild read.
pub fn obj_to_gcbox_generation_offset() -> i32 {
  std::mem::offset_of!(GcBox, generation) as i32 - std::mem::offset_of!(GcBox, obj) as i32
}

/// Byte offset from a `*const Obj` known (via `obj_tag`) to be
/// `Obj::Native` to that native's `func` pointer.
///
/// Exists so a compiled call site can guard on WHICH NATIVE a callee
/// register holds without baking the object's address, which a minor
/// collection would invalidate the first time it promoted it; the
/// same hazard `obj_closure_function_offset` exists for, and the reason
/// `alloc_native` deliberately stays a young allocation.
///
/// A `NativeFn` is a `'static` function pointer, so it is stable for
/// the life of the program and unique per registered builtin.
pub fn obj_native_func_offset() -> usize {
  obj_payload_offset() + std::mem::offset_of!(NativeFunction, func)
}

/// Byte offset from a `*const Obj` known (via `obj_tag`) to be
/// `Obj::Closure` to that closure's `function` field; the tagged
/// `Value` naming its prototype.
///
/// Exists so a compiled call site can guard on WHICH FUNCTION a callee
/// register holds rather than on the closure's own address. That
/// distinction is load-bearing: `alloc_closure` only forces class
/// methods into the non-moving old generation, so an ordinary
/// top-level function's closure is born in the nursery and RELOCATES
/// the first time it survives a minor collection. Any guard that baked
/// such a closure's address would silently stop matching from that
/// point on, disabling whatever fast path it protects for the rest of
/// the run. A prototype never moves (`alloc_function` is always
/// `alloc_old`), so guarding on it stays true for the life of the
/// program.
pub fn obj_closure_function_offset() -> usize {
  obj_payload_offset() + std::mem::offset_of!(ObjClosure, function)
}

/// Byte offset from a `*const ObjFunction` to its own compiled-entry
/// cell (`JitInfo::entry`). Every direct call generated code makes reads
/// the callee's entry from here on each call rather than trusting a
/// value baked at the caller's own compile time. The callee's code can
/// change after that in both directions: a constructor often finishes
/// compiling after the caller that constructs it, and a function that
/// deoptimizes drops its code for good. A baked copy would miss the
/// first and keep calling into the second, bailing out on every call.
///
/// Sound to read as a plain `u64` with no further interpretation:
/// `Cell<Option<EntryFn>>` has a null-pointer niche (a function pointer
/// is never validly null), so `0` and "the entry address" are the
/// type's own only two representations; no separate `is_some` tag
/// byte to also read.
pub const fn obj_function_jit_entry_offset() -> usize {
  std::mem::offset_of!(ObjFunction, jit) + std::mem::offset_of!(JitInfo, entry)
}

pub fn obj_func_proto_offset() -> usize {
  obj_payload_offset()
}

pub const fn obj_function_arity_offset() -> usize {
  std::mem::offset_of!(ObjFunction, arity)
}

pub const fn obj_function_variadic_offset() -> usize {
  std::mem::offset_of!(ObjFunction, variadic)
}

pub const fn obj_function_num_registers_offset() -> usize {
  std::mem::offset_of!(ObjFunction, num_registers)
}

pub const fn obj_function_is_method_offset() -> usize {
  std::mem::offset_of!(ObjFunction, is_method)
}

/// Byte offset from a `*const Obj` known (via `obj_tag`) to be
/// `Obj::List` to the start of its `ListStorage`.
///
/// Measured from a real probe object rather than derived, for the same
/// reason `obj_payload_offset` is: `RefCell`'s own field order is not
/// guaranteed, so the only honest way to learn where its value sits is
/// to ask a live one via `as_ptr()`. Everything past that point IS
/// guaranteed; `ListStorage` is `#[repr(C)]` precisely so compiled
/// code can read its `ptr`/`len` directly (see `vm::list`).
pub fn obj_list_storage_offset() -> usize {
  static OFFSET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
  *OFFSET.get_or_init(|| {
    let probe = Obj::List(RefCell::new(ListStorage::new()));
    let obj_addr = &probe as *const Obj as usize;
    let storage_addr = match &probe {
      Obj::List(cell) => cell.as_ptr() as usize,
      _ => unreachable!(),
    };
    storage_addr - obj_addr
  })
}

/// Byte offset from a proven-`Obj::List` pointer to the element data
/// pointer; what `jit::codegen` loads instead of calling back into
/// Rust for it.
pub fn obj_list_ptr_offset() -> i32 {
  (obj_list_storage_offset() + crate::vm::list::LIST_PTR_OFFSET as usize) as i32
}

/// `obj_list_ptr_offset`'s sibling for the element count.
pub fn obj_list_len_offset() -> i32 {
  (obj_list_storage_offset() + crate::vm::list::LIST_LEN_OFFSET as usize) as i32
}

pub fn obj_list_cap_offset() -> i32 {
  (obj_list_storage_offset() + crate::vm::list::LIST_CAP_OFFSET as usize) as i32
}

/// `obj_list_ptr_offset`'s sibling for the inline element buffer, which
/// is where the elements live whenever the data pointer is null: see
/// `vm::list::ListStorage`.
pub fn obj_list_inline_offset() -> i32 {
  (obj_list_storage_offset() + crate::vm::list::LIST_INLINE_OFFSET as usize) as i32
}

/// `obj_to_gcbox_generation_offset`'s sibling for the `remembered`
/// flag: see its docs.
pub fn obj_to_gcbox_remembered_offset() -> i32 {
  std::mem::offset_of!(GcBox, remembered) as i32 - std::mem::offset_of!(GcBox, obj) as i32
}

/// `Obj::Str`'s ASCII flag: nobody has asked yet.
pub const ASCII_UNKNOWN: u8 = 0;

/// Byte length from which a non-ASCII string keeps an index of where
/// its characters start rather than walking to them. Compiled code
/// counts a shorter string's characters itself and leaves a longer one
/// to the runtime, which has the count in that index.
pub const STR_INDEXED_FROM: usize = 256;

/// `Obj::Str`'s ASCII flag: every byte is below 0x80, so a codepoint
/// index is also a byte index.
pub const ASCII_YES: u8 = 1;

/// `Obj::Str`'s ASCII flag: at least one multi-byte codepoint, so a
/// codepoint index says nothing about a byte offset.
pub const ASCII_NO: u8 = 2;

/// `Obj::Str`'s flag for a flat string that `+` produced, ASCII not yet
/// known. Appending to one builds a rope rather than copying it again,
/// while a string that is concatenated once and then read never pays
/// for one.
pub const STR_CONCAT: u8 = 3;

/// `Obj::Str`'s flag for a rope, whose pieces sit where a flat string
/// keeps its `String`. Compiled code reads a string's data pointer and
/// length straight out of the object, so it has to rule this out first.
/// Its index paths do that already, since they only proceed on
/// `ASCII_YES`.
pub const STR_ROPE: u8 = 4;

/// Byte offset from a proven-`Obj::Str` pointer to its cached ASCII
/// flag, for compiled code to read directly.
///
/// Measured against a live probe rather than assumed, for the same
/// reason `obj_str_data_offsets` measures: where the flag lands inside
/// the variant depends on how `String` itself is laid out, which is not
/// a language guarantee. Taken as the difference between the field's
/// own address and the enum's, so it stays right whatever that layout
/// turns out to be.
pub fn obj_str_ascii_offset() -> i32 {
  static OFFSET: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
  *OFFSET.get_or_init(|| {
    let probe = Obj::string(String::from("probe"));
    let base = &probe as *const Obj as usize;

    match &probe {
      Obj::Str(string) => (string.form() as *const Cell<u8> as usize - base) as i32,
      _ => unreachable!("the probe was just built as an Obj::Str"),
    }
  })
}

/// Byte offsets from a proven-`Obj::Str` pointer to that `String`'s
/// heap data pointer and UTF-8 BYTE length (not the codepoint count
/// `StringIntrinsic::Length` computes; that's a scan over these same
/// bytes); what `jit::codegen` reads directly for `StringIntrinsic::
/// IsEmpty`/`Length` instead of calling back into Rust for either.
///
/// Unlike `obj_list_storage_offset`, there's no `#[repr(C)]` type of
/// ours to lean on here: `Obj::Str` wraps a plain `std::String`, whose
/// internal field layout (order, or even which fields exist) is not
/// part of any language guarantee. What IS guaranteed is that the
/// standard library picks exactly ONE layout for `String` per compiled
/// build, the same one for every `String` value that build ever
/// creates; so measuring it once against a live probe and caching
/// the result is sound for the same reason `obj_list_storage_offset`'s
/// own `RefCell` probe is: whatever offsets are found here are the
/// offsets every OTHER `String` in this exact binary was laid out
/// with too, not just this one probe.
///
/// The probe deliberately over-allocates capacity (`with_capacity(64)`
/// then `push_str` a short probe text) so its length and capacity are
/// GUARANTEED distinct values; `String::from(short_literal)` alone
/// would allocate exact-fit, making `len == capacity`, which would
/// make the two indistinguishable by value.
///
/// Only the `String`'s own words are searched, never the whole `Obj`
/// around it. The enum has padding, and padding holds whatever was on
/// the stack before, which can include a copy of the very `String`
/// being moved into place.
fn obj_str_data_offsets() -> (i32, i32, i32) {
  static OFFSETS: std::sync::OnceLock<(i32, i32, i32)> = std::sync::OnceLock::new();
  *OFFSETS.get_or_init(|| {
    let mut probe_string = String::with_capacity(64);
    probe_string.push_str("zuri-string-offset-probe");
    let want = [
      probe_string.as_ptr() as usize,
      probe_string.len(),
      probe_string.capacity(),
    ];

    let probe = Obj::string(probe_string);
    let Obj::Str(string) = &probe else {
      unreachable!("the probe was just built as an Obj::Str")
    };
    let text = string.flat_text();
    let base = (text as *const String as usize - &probe as *const Obj as usize) as i32;
    let [ptr, len, cap] = word_offsets(text, want, "String");

    (base + ptr, base + len, base + cap)
  })
}

/// Where each of `want` sits among the words of `value`, as byte
/// offsets from its start. `T` must be made of whole initialized words
/// with no padding, which holds for `String` and `Vec`, and each wanted
/// value must turn up exactly once.
fn word_offsets<T, const N: usize>(value: &T, want: [usize; N], what: &str) -> [i32; N] {
  let word = std::mem::size_of::<usize>();
  let size = std::mem::size_of::<T>();
  assert_eq!(size % word, 0, "{what} is not a whole number of words");

  let words = unsafe { std::slice::from_raw_parts(value as *const T as *const usize, size / word) };

  want.map(|wanted| {
    let mut found = words.iter().enumerate().filter(|(_, w)| **w == wanted);
    let (index, _) = found
      .next()
      .unwrap_or_else(|| panic!("{what}: {wanted:#x} is not among its words"));
    assert!(
      found.next().is_none(),
      "{what}: {wanted:#x} appears more than once"
    );
    (index * word) as i32
  })
}

/// Byte offset from a proven-`Obj::Str` pointer to the string's raw
/// UTF-8 byte data: see `obj_str_data_offsets`'s own docs.
pub fn obj_str_ptr_offset() -> i32 {
  obj_str_data_offsets().0
}

/// `obj_str_ptr_offset`'s sibling for the BYTE length (not codepoint
/// count): see `obj_str_data_offsets`'s own docs.
pub fn obj_str_len_offset() -> i32 {
  obj_str_data_offsets().1
}

/// The byte stream counterpart to `obj_str_data_offsets`, measured
/// the same way on the `Vec` inside the `RefCell`.
fn obj_bytes_data_offsets() -> (i32, i32, i32) {
  static OFFSETS: std::sync::OnceLock<(i32, i32, i32)> = std::sync::OnceLock::new();
  *OFFSETS.get_or_init(|| {
    let mut probe_vec: Vec<u8> = Vec::with_capacity(64);
    probe_vec.extend_from_slice(b"zuri-bytes-offset-probe");
    let want = [
      probe_vec.as_ptr() as usize,
      probe_vec.len(),
      probe_vec.capacity(),
    ];

    let probe = Obj::Bytes(std::cell::RefCell::new(probe_vec));
    let Obj::Bytes(cell) = &probe else {
      unreachable!("the probe was just built as an Obj::Bytes")
    };
    let data = unsafe { &*cell.as_ptr() };
    let base = (data as *const Vec<u8> as usize - &probe as *const Obj as usize) as i32;
    let [ptr, len, cap] = word_offsets(data, want, "Vec<u8>");

    (base + ptr, base + len, base + cap)
  })
}

/// How `JitInfo::global_slot_cache` holds a slot of a module's own
/// table: `-2 - slot`, which keeps it apart from a root slot and from
/// `-1`, nothing resolved.
pub fn module_slot_entry(slot: u32) -> i64 {
  -2 - slot as i64
}

/// A `JitInfo::global_slot_cache` entry read back: `Some((true, slot))`
/// for a root slot, `Some((false, slot))` for a slot of the function's
/// own module, `None` while nothing has resolved.
pub fn decode_global_entry(entry: i64) -> Option<(bool, u32)> {
  match entry {
    0.. => Some((true, entry as u32)),
    -1 => None,
    _ => Some((false, (-2 - entry) as u32)),
  }
}

/// The address of a module's slot table, the `Vec` its globals live
/// in, for compiled code to read a global through. The `Vec` itself
/// sits inside the module's boxed state, which never moves and lives
/// as long as the module, and every function of the module holds the
/// module. Its buffer can move when the module defines another global,
/// so code reads the data pointer from it afresh each time, at
/// `module_slots_ptr_offset()`.
pub fn module_slots_table(module: Value) -> usize {
  let m = module.as_module();
  &m.namespace.slots as *const Vec<Cell<Value>> as usize
}

/// Byte offset of the data pointer within a module's slot table: see
/// `module_slots_table`. Measured on a probe, as `obj_bytes_data_offsets`
/// measures its `Vec`.
pub fn module_slots_ptr_offset() -> i32 {
  static OFFSET: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
  *OFFSET.get_or_init(|| {
    let mut probe: Vec<Cell<Value>> = Vec::with_capacity(16);
    probe.push(Cell::new(Value::nil()));
    let want = [probe.as_ptr() as usize, probe.len(), probe.capacity()];
    let [ptr, _, _] = word_offsets(&probe, want, "Vec<Cell<Value>>");
    ptr
  })
}

/// Byte offset from a proven-`Obj::Bytes` pointer to the bytes data buffer.
pub fn obj_bytes_ptr_offset() -> i32 {
  obj_bytes_data_offsets().0
}

/// Byte offset from a proven-`Obj::Bytes` pointer to the bytes length.
pub fn obj_bytes_len_offset() -> i32 {
  obj_bytes_data_offsets().1
}

/// Byte offset from a proven-`Obj::Bytes` pointer to the capacity of its
/// data buffer, for an append that writes in place while there is room.
pub fn obj_bytes_cap_offset() -> i32 {
  obj_bytes_data_offsets().2
}

fn obj_range_data_offsets() -> (i32, i32, i32) {
  static OFFSETS: std::sync::OnceLock<(i32, i32, i32)> = std::sync::OnceLock::new();
  *OFFSETS.get_or_init(|| {
    let probe = Obj::Range {
      lower: 1.0,
      upper: 2.0,
      step: std::cell::Cell::new(3.0),
    };
    let obj_addr = &probe as *const Obj as usize;
    match &probe {
      Obj::Range { lower, upper, step } => {
        let lo_off = (lower as *const f64 as usize) - obj_addr;
        let hi_off = (upper as *const f64 as usize) - obj_addr;
        let step_off = (step.as_ptr() as usize) - obj_addr;
        (lo_off as i32, hi_off as i32, step_off as i32)
      },
      _ => unreachable!(),
    }
  })
}

/// Byte offset from a proven-`Obj::Range` pointer to its lower bound (f64).
pub fn obj_range_lower_offset() -> i32 {
  obj_range_data_offsets().0
}

/// Byte offset from a proven-`Obj::Range` pointer to its upper bound (f64).
pub fn obj_range_upper_offset() -> i32 {
  obj_range_data_offsets().1
}

/// Byte offset from a proven-`Obj::Range` pointer to its step cell (f64).
pub fn obj_range_step_offset() -> i32 {
  obj_range_data_offsets().2
}

#[cfg(test)]
mod gcbox_layout_tests {
  use super::*;

  /// The two offsets `jit::codegen`'s inlined write barrier reads
  /// through, checked against a REAL allocated object rather than
  /// against `offset_of!` again; i.e. that applying them to a
  /// `*const Obj` handed out by `Heap::alloc` actually lands on that
  /// object's own header bytes, and that those bytes read back as the
  /// values `write_barrier` itself would have inspected.
  #[test]
  fn barrier_offsets_land_on_real_header_bytes() {
    assert_eq!(Generation::Old as u8, GENERATION_OLD_BYTE);

    let mut heap = Heap::default();
    let v = heap.alloc(Obj::string(String::from("probe")));
    let obj = v.as_obj();
    let gen_addr = unsafe { (obj as *const u8).offset(obj_to_gcbox_generation_offset() as isize) };
    let rem_addr = unsafe { (obj as *const u8).offset(obj_to_gcbox_remembered_offset() as isize) };

    // Freshly allocated: young, never remembered.
    assert_eq!(unsafe { *gen_addr }, Generation::Young as u8);
    assert_eq!(unsafe { *rem_addr }, 0);

    // Forcing the box old and running the real barrier must be visible
    // through those same two addresses.
    let gcbox = unsafe { &*Heap::gcbox_of(obj) };
    gcbox.generation.set(Generation::Old);
    assert_eq!(unsafe { *gen_addr }, GENERATION_OLD_BYTE);
    write_barrier(obj);
    assert_eq!(unsafe { *rem_addr }, 1);
  }

  /// `obj_native_func_offset` must land on a real native's own `func`
  /// pointer, checked against an actual allocation.
  #[test]
  fn native_func_offset_lands_on_fn_pointer() {
    fn probe_fn(_ctx: &mut ZuriContext) -> Result<Value, String> {
      Ok(Value::nil())
    }
    let mut heap = Heap::default();
    let v = heap.alloc_native(NativeFunction {
      name: "probe",
      min_arity: 0,
      variadic: false,
      is_method: false,
      func: probe_fn,
    });
    let obj = v.as_obj();
    assert_eq!(unsafe { (*obj).tag() }, OBJ_TAG_NATIVE);
    let slot = unsafe { (obj as *const u8).add(obj_native_func_offset()) as *const usize };
    assert_eq!(unsafe { *slot }, probe_fn as *const () as usize);
  }

  /// `obj_str_ptr_offset`/`obj_str_len_offset` must land on a REAL
  /// allocated string's actual data pointer and byte length; checked
  /// against a fresh allocation distinct from the probe
  /// `obj_str_data_offsets` measures against internally, and with a
  /// length that (unlike the internal probe) is NOT ASCII, to also
  /// confirm the length these offsets expose is bytes, not codepoints.
  #[test]
  fn str_offsets_land_on_real_data_and_len() {
    let mut heap = Heap::default();
    let text = "héllo wörld"; // 11 codepoints, 13 UTF-8 bytes
    let v = heap.alloc_string(text.to_string());
    let obj = v.as_obj();
    assert_eq!(unsafe { (*obj).tag() }, OBJ_TAG_STR);

    let ptr_slot =
      unsafe { (obj as *const u8).offset(obj_str_ptr_offset() as isize) as *const usize };
    let len_slot =
      unsafe { (obj as *const u8).offset(obj_str_len_offset() as isize) as *const usize };
    let data_ptr = unsafe { *ptr_slot } as *const u8;
    let byte_len = unsafe { *len_slot };

    assert_eq!(byte_len, text.len());
    assert_ne!(byte_len, text.chars().count());
    let bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
    assert_eq!(bytes, text.as_bytes());
  }

  /// `obj_bytes_ptr_offset`/`obj_bytes_len_offset` must land on a REAL
  /// allocated Bytes object's actual data pointer and byte length.
  #[test]
  fn bytes_offsets_land_on_real_data_and_len() {
    let mut heap = Heap::default();
    let raw = vec![0x12u8, 0x34, 0x56, 0x78];
    let v = heap.alloc_bytes(raw.clone());
    let obj = v.as_obj();
    assert_eq!(unsafe { (*obj).tag() }, OBJ_TAG_BYTES);

    let ptr_slot =
      unsafe { (obj as *const u8).offset(obj_bytes_ptr_offset() as isize) as *const usize };
    let len_slot =
      unsafe { (obj as *const u8).offset(obj_bytes_len_offset() as isize) as *const usize };
    let data_ptr = unsafe { *ptr_slot } as *const u8;
    let byte_len = unsafe { *len_slot };

    assert_eq!(byte_len, raw.len());
    let bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
    assert_eq!(bytes, raw.as_slice());
  }

  /// `obj_closure_function_offset` must land on a real closure's own
  /// `function` field, checked against an actual allocation rather than
  /// against `offset_of!` a second time.
  #[test]
  fn closure_function_offset_lands_on_prototype() {
    let mut heap = Heap::default();
    let proto = heap.alloc_function(ObjFunction {
      name: String::from("probe"),
      variadic: false,
      chunk: Chunk::new(),
      arity: 0,
      num_registers: 1,
      upvalues: Vec::new(),
      is_method: false,
      owning_class_name: None,
      source_path: std::rc::Rc::from("<probe>"),
      globals_module: None,
      jit: JitInfo::new(0),
    });
    let closure = heap.alloc_closure(ObjClosure {
      function: proto,
      upvalues: SmallVec::new(),
    });
    let obj = closure.as_obj();
    assert_eq!(unsafe { (*obj).tag() }, OBJ_TAG_CLOSURE);
    let slot = unsafe { (obj as *const u8).add(obj_closure_function_offset()) as *const Value };
    assert_eq!(unsafe { *slot }.to_bits(), proto.to_bits());

    let proto_obj = proto.as_obj();
    assert_eq!(unsafe { (*proto_obj).tag() }, OBJ_TAG_FUNC);
    let raw_proto_ptr = unsafe {
      *((proto_obj as *const u8).add(obj_func_proto_offset()) as *const *const ObjFunction)
    };
    assert_eq!(raw_proto_ptr, proto.as_func() as *const ObjFunction);
    let arity = unsafe { *((raw_proto_ptr as *const u8).add(obj_function_arity_offset())) };
    assert_eq!(arity, 0);
    let num_regs =
      unsafe { *((raw_proto_ptr as *const u8).add(obj_function_num_registers_offset())) };
    assert_eq!(num_regs, 1);
  }

  #[test]
  fn inline_list_layout_matches_alloc_list() {
    assert_eq!(std::mem::size_of::<GcBox>(), 64);
    assert_eq!(std::mem::offset_of!(GcBox, obj), 16);
    assert_eq!(obj_list_storage_offset(), 16);
    assert_eq!(obj_list_ptr_offset(), 16);
    assert_eq!(obj_list_len_offset(), 24);
    assert_eq!(obj_list_cap_offset(), 28);
    assert_eq!(obj_list_inline_offset(), 32);

    let mut heap = Heap::default();
    let v0 = Value::number(100.0);
    let v1 = Value::number(200.0);
    let list_val = heap.alloc_list(vec![v0, v1]);
    let obj = list_val.as_obj();
    let gcbox_ptr = Heap::gcbox_of(obj) as *const u64;

    // Word 0 (bytes 0..7): live=1, marked=0, gen=Young(0), remembered=0,
    // chunk_idx = the heap's current young epoch
    assert_eq!(unsafe { *gcbox_ptr.add(0) }, heap.young_header);
    // Word 1 (bytes 8..15): list_next = null
    assert_eq!(unsafe { *gcbox_ptr.add(1) }, 0u64);
    // Word 2 (bytes 16..23): Obj tag = OBJ_TAG_LIST (3)
    assert_eq!(unsafe { (*obj).tag() }, OBJ_TAG_LIST);
    // Word 3 (bytes 24..31): RefCell borrow counter = 0
    assert_eq!(unsafe { *gcbox_ptr.add(3) }, 0u64);
    // Word 4 (bytes 32..39): ListStorage::ptr = null (inline elements)
    assert_eq!(unsafe { *gcbox_ptr.add(4) }, 0u64);
    // Word 5 (bytes 40..47): len=2 (u32), cap=0 (u32)
    assert_eq!(unsafe { *gcbox_ptr.add(5) }, 2u64);
    // Word 6 (bytes 48..55): inline[0] = v0
    assert_eq!(unsafe { *gcbox_ptr.add(6) }, v0.to_bits());
    // Word 7 (bytes 56..63): inline[1] = v1
    assert_eq!(unsafe { *gcbox_ptr.add(7) }, v1.to_bits());
  }

  #[test]
  fn range_layout_matches_offsets() {
    let mut heap = Heap::default();
    let v = heap.alloc(Obj::Range {
      lower: 12.5,
      upper: 99.5,
      step: Cell::new(2.5),
    });
    let obj = v.as_obj();
    assert_eq!(unsafe { (*obj).tag() }, OBJ_TAG_RANGE);
    let lo_ptr =
      unsafe { (obj as *const u8).offset(obj_range_lower_offset() as isize) as *const f64 };
    let hi_ptr =
      unsafe { (obj as *const u8).offset(obj_range_upper_offset() as isize) as *const f64 };
    let step_ptr =
      unsafe { (obj as *const u8).offset(obj_range_step_offset() as isize) as *const f64 };
    assert_eq!(unsafe { *lo_ptr }, 12.5);
    assert_eq!(unsafe { *hi_ptr }, 99.5);
    assert_eq!(unsafe { *step_ptr }, 2.5);
  }
}

/// Wraps every heap object with an inline GC mark bit so marking is a
/// pointer dereference instead of a HashSet insert.
///
/// Also carries the generational-GC bookkeeping (`generation`,
/// `remembered`/`list_next`, `chunk_idx`). The OLD generation is
/// non-moving: once a `GcBox` lives in `Heap::chunks`, its address
/// never changes for the rest of its life, which is what lets a
/// `Value` stay a bare `Copy` pointer with no indirection for
/// anything that's ever been promoted. The YOUNG generation is NOT
/// non-moving, though: an object born into the nursery (see
/// `Heap::alloc`) gets relocated for real, via an actual copy, the
/// first time it survives a minor collection (see
/// `Heap::forward_or_promote`/`VM::collect_minor`); "promotion" is
/// a genuine address change, not a bit-flip. `Value` still stays a
/// bare pointer safely, but the invariant that makes it sound is
/// broader now: every reference to a young object gets found and
/// rewritten as part of that same collection, not that addresses
/// never change at all. `GcBox`'s own layout is shared identically by
/// both generations specifically so that fixed-offset trick
/// (`gcbox_of`) doesn't need to know or care which one a given
/// pointer currently belongs to.
/// Field order here is deliberate, not incidental: `#[repr(C)]` lays
/// fields out in DECLARATION order with natural alignment padding, no
/// reordering, so the four single-byte flags plus `chunk_idx` (a
/// `u32`, not `usize`; chunks never remotely approach 4 billion) are
/// grouped first to pack into exactly 8 bytes with zero padding,
/// before the two 8-byte-aligned fields. The "obvious" declaration
/// order (bools, then `size`, then the pointer fields) leaves multiple
/// 6-byte alignment gaps instead; 24 extra bytes per object instead
/// of 8, which is real allocation throughput lost on every single
/// object in an allocation-heavy workload.
#[repr(C)]
struct GcBox {
  live: Cell<bool>,
  marked: Cell<bool>,
  generation: Cell<Generation>,
  /// For an old box: set once it has been pushed onto the remembered-set
  /// list (see `write_barrier`), so a second write to the same object
  /// before the next minor collection doesn't push it again.
  ///
  /// For a young box, which the write barrier never looks at: set once
  /// it has survived a minor collection and been copied into the
  /// survivor space. Surviving a second one promotes it. Compiled code's
  /// inline allocation writes it clear, as `Heap::young_header` has it.
  remembered: Cell<bool>,
  /// For an old box, the index into `Heap::chunks` of the chunk that
  /// owns it. For a young box, the nursery epoch it was allocated in
  /// (see `Heap::young_epoch`): a young box is alive only while this
  /// matches the heap's current epoch, which is what lets a minor
  /// collection retire every dead nursery object at once without
  /// touching any of them.
  chunk_idx: u32,
  /// Intrusive singly-linked list, threaded through `GcBox` itself,
  /// used for BOTH the remembered set and the young-generation set --
  /// never both at once for the same box (a box is only ever in one of
  /// these lists at a time), so sharing the one field costs nothing.
  /// `null` when not linked into either list.
  list_next: Cell<*const GcBox>,
  obj: Obj,
}

/// One fixed-capacity block of GcBox storage. Never grows past
/// `CHUNK_SIZE` (enforced in `Heap::alloc`), so its backing buffer never
/// reallocates; every pointer handed out into a chunk stays valid for
/// the chunk's whole lifetime, which is the whole lifetime of `Heap`.
/// Moving the `Chunk` struct itself (e.g. when the outer `chunks: Vec`
/// grows) only moves the Vec's (ptr, len, cap) header, never the buffer
/// it points at; so that's safe too.
struct GcChunk {
  slots: Vec<GcBox>,
  /// Dead slots within THIS chunk, ready for reuse with no allocator
  /// call. Kept local (not a heap-wide free list) specifically so that
  /// when `live_count` hits zero, dropping the whole `Chunk` also drops
  /// this list; nothing outside needs to be purged or cross-referenced.
  free: Vec<*mut GcBox>,
  /// How many slots in this chunk are currently live. When this hits
  /// zero, every slot in the chunk is garbage and the whole chunk (and
  /// its backing allocation) can be dropped.
  live_count: usize,
}

/// Owns every heap object for the lifetime of the VM. Values only ever hold
/// *const Obj pointers into this arena, never real ownership, which is what
/// lets a Value stay a plain Copy u64.
pub struct Heap {
  /// `None` marks a chunk that's been reclaimed; kept as a hole
  /// rather than removed, so no other chunk's index ever shifts.
  chunks: Vec<Option<GcChunk>>,
  /// Stack of chunk indices known to have spare capacity (a free slot,
  /// or room left to bump-allocate into). Checked before creating a new
  /// chunk; entries are popped once exhausted or found reclaimed.
  candidates: Vec<usize>,
  /// Running total of `approx_size()` across every object outside the
  /// young generation, compared against `next_gc` to decide when the VM
  /// should pause and collect. Young objects are counted in
  /// `young_bytes_allocated` alone, so allocating one, which compiled
  /// code does inline, updates a single count.
  old_bytes: usize,
  /// The `old_bytes` threshold that triggers the next collection.
  /// Grows with live heap size after each sweep (see `sweep`), the same
  /// self-tuning strategy clox uses, so steady-state programs settle
  /// into collecting roughly every time the heap doubles rather than
  /// thrashing on a fixed budget.
  next_gc: usize,
  /// `bytes_allocated()` as the last full collection left it: the live
  /// heap, since a full collection empties the nursery first.
  live_after_collection: usize,
  /// The most this heap ever lets its young generation grow to before a
  /// minor collection; `nursery_ceiling`, or at most
  /// `ISOLATE_YOUNG_CEILING` for an isolate's own heap. Fixed for the
  /// heap's whole life, which is what lets `jit::codegen` bake it in as
  /// an immediate.
  young_ceiling: usize,
  /// The size the young generation starts at and never shrinks below:
  /// see `nursery_floor`.
  young_floor: usize,
  /// The young generation's budget for the cycle in progress, somewhere
  /// between the floor and the ceiling: see `resize_young`.
  young_budget: usize,
  /// `young_ceiling - young_budget`. Every cycle's count in
  /// `young_bytes_allocated` starts from here rather than from zero, so
  /// compiled code comparing that count against the fixed ceiling still
  /// owes a collection exactly when the current budget is spent.
  young_offset: usize,
  /// When the cycle in progress began, at the last minor collection or
  /// when the heap was made. How long a cycle takes to fill tells
  /// `resize_young` whether the program still needs its budget.
  cycle_start: std::time::Instant,
  /// Young objects carried into this cycle: the survivors the last minor
  /// collection kept young. With the slots filled in the nursery since,
  /// they make up the whole young generation; see `young_objects`.
  young_carried: usize,
  /// Bytes allocated into the young generation since the last minor
  /// (or major) collection, counted up from `young_offset`; deliberately
  /// tracked apart from `old_bytes`, which major collection keys off.
  /// This is what lets a minor collection trigger far more often, on a
  /// far smaller budget. Use `young_bytes` for the bytes themselves.
  young_bytes_allocated: usize,
  /// Mirror of needs_minor_gc() || needs_major_gc() for JIT safepoints
  pub jit_gc_needed: bool,
  /// The young generation's own storage: bump-allocated, chunked
  /// EXACTLY like `chunks` is for the old generation, and for the
  /// same reason; each individual `NurseryChunk`'s own buffer is
  /// reserved at a fixed capacity and never reallocates once
  /// created, so a `Value` pointing into one stays valid for as long
  /// as that chunk exists, but the OUTER `Vec` here is free to grow
  /// without bound: growing it only ever moves lightweight `(ptr,
  /// len, cap)` headers, never the `GcBox` storage a chunk's own
  /// `slots` buffer owns (identical reasoning to `chunks`' own doc
  /// comment on `GcChunk`). This is what lets young allocation grow
  /// completely unbounded between minor collections with no capacity
  /// to guess, overflow, or synchronously collect against mid-alloc.
  ///
  /// Every object here lives at wherever `alloc`'s bump-push left it
  /// until the next minor collection either copies it out to old-gen
  /// storage (it survived) or drops it in place (it didn't): see
  /// `VM::collect_minor` and `reset_nursery`.
  nursery_chunks: Vec<NurseryChunk>,
  /// Index into `nursery_chunks` of the chunk `alloc` is currently
  /// bump-allocating into. Reset to 0 by `reset_nursery`, since every
  /// retained chunk starts that next cycle empty and ready for reuse
  /// in order: see `retained_nursery_chunks` for why
  /// `alloc` walks forward through already-allocated chunks instead of
  /// just always using `nursery_chunks.last()` (which would skip past
  /// every retained-but-not-yet-touched chunk straight to allocating a
  /// brand new one, defeating the whole point of retaining them).
  nursery_fill_idx: usize,
  /// Bump-allocation cursor into the ACTIVE nursery chunk
  /// (`nursery_chunks[nursery_fill_idx]`): the address of the next free
  /// `GcBox` slot. `nursery_end` is one past that chunk's last usable
  /// slot, so `alloc`'s entire fast path is "compare, bump, write".
  ///
  /// Both are null before the first allocation of a cycle, which the
  /// same `cur == end` comparison already routes to `refill_nursery` --
  /// no separate initialization check.
  ///
  /// **While a chunk is active, this cursor; NOT that chunk's
  /// `slots.len()`; is the source of truth for how many slots are in
  /// use.** `Vec::push` cannot be the allocation step if generated code
  /// is ever to perform it inline (see `jit::codegen`'s allocation fast
  /// path and `Obj`'s own docs on the `#[repr(C, u8)]` layout that
  /// exists for exactly this), so the length is written back lazily,
  /// by `sync_active_chunk_len`, which MUST run before anything
  /// iterates `nursery_chunks`.
  nursery_cur: *mut GcBox,
  /// One past the last usable slot of the active chunk: see
  /// `nursery_cur`.
  nursery_end: *mut GcBox,
  /// Compile-time string constants, deduplicated by content: see
  /// `alloc_string_old`. Entries live for the whole program (they are a
  /// constant pool, bounded by the program's own text), and are marked
  /// as roots by `VM::collect_garbage`.
  interned_strings: FxHashMap<Box<str>, Value>,
  /// Recycled `FieldStorage` buffers, keyed by their exact field count
  /// (a class's `field_count` is fixed for its whole lifetime, so a
  /// buffer freed for one instance of a class is immediately valid for
  /// the NEXT instance of any class with that same field count; no
  /// bug-prone "close enough" resizing). Populated by `reset_nursery`
  /// when a dead `Obj::Instance` is reclaimed (its `FieldStorage`'s
  /// backing allocation is pulled out via `into_raw_parts` instead of
  /// being freed) and drained by `alloc_instance`, turning what used to
  /// be a real `malloc`+`free` pair on every short-lived instance into
  /// a plain `Vec::pop`/`push` most of the time. Bounded by total
  /// retained bytes (see `FIELD_STORAGE_POOL_BUDGET_FACTOR`) so a
  /// one-off burst of a rarely-used field count doesn't hold memory
  /// forever; exactly the same "retain some, drop the rest" tradeoff
  /// `retained_nursery_chunks` already makes for nursery chunks.
  field_storage_pool: FieldStoragePool,
  /// Which nursery cycle this is. Stamped into every young box's
  /// `chunk_idx` at allocation and advanced by `reset_nursery`, so a
  /// box from any earlier cycle, whose bytes are still sitting in a
  /// retained chunk, reads as dead without anything having written to
  /// it. Starts at 1; 0 is never a live epoch (see `advance_epoch`).
  young_epoch: u32,
  /// The first header word of a young box allocated this cycle: `live`
  /// set and `young_epoch` in the `chunk_idx` half. Compiled code that
  /// bump-allocates inline stores this word as-is rather than
  /// rebuilding it.
  young_header: u64,
  /// Objects in the old generation, which a minor collection leaves
  /// alone; `object_count` adds the young ones.
  old_live_count: usize,
  /// What this cycle's minor collection has promoted so far, in
  /// objects and in `approx_size` bytes. A reset keeps these and
  /// discards the rest of the young generation's accounting.
  promoted_count: usize,
  promoted_bytes: usize,
  /// Young objects whose payload owns memory outside the heap (a
  /// string's buffer, a list's spilled elements, a dict, ...). Only
  /// these need anything done when they die, so `reset_nursery` visits
  /// this list rather than the whole nursery.
  ///
  /// The `Vec` is only ever used for its buffer: its length stays 0 and
  /// `finalize_cur`/`finalize_end` bound the entries, so compiled code
  /// can append with a compare, a store and a bump.
  finalize_buf: Vec<*const GcBox>,
  finalize_cur: *mut *const GcBox,
  finalize_end: *mut *const GcBox,
  /// Field cells for young instances with more than `INLINE_FIELDS`
  /// fields, bump-allocated and reset wholesale by `reset_nursery`. A
  /// survivor is given a buffer of its own on promotion, so nothing
  /// outlives a cycle in here.
  field_arena_chunks: Vec<Box<[Cell<Value>]>>,
  field_arena_idx: usize,
  field_arena_cur: *mut Cell<Value>,
  field_arena_end: *mut Cell<Value>,
  /// Young objects that have survived one minor collection, copied out
  /// of eden into chunks of their own so the next cycle's allocation can
  /// reuse eden from the start. A survivor that is still reachable at
  /// the next minor collection is promoted; one that is not dies young
  /// after all, which is the point: a structure that happened to be
  /// under construction when a collection ran would otherwise go
  /// straight to the old generation and cost a major collection to
  /// reclaim.
  survivor_chunks: Vec<NurseryChunk>,
  /// Where the minor collection in progress copies this cycle's
  /// survivors. Becomes `survivor_chunks` when it finishes.
  survivor_next: Vec<NurseryChunk>,
  /// Emptied survivor chunks kept for reuse.
  survivor_spare: Vec<NurseryChunk>,
  /// Survivors copied by the minor collection in progress, in objects
  /// and `approx_size` bytes, and those of them that need finalizing,
  /// for the next cycle's finalization list.
  survivor_count: usize,
  survivor_bytes: usize,
  survivor_finalize: Vec<*const GcBox>,
  /// Set for the length of a minor collection that must leave the
  /// nursery empty: every reachable young object is promoted, whatever
  /// its age. See `VM::collect_minor_promoting_all`.
  promote_all: bool,
  /// Whether first-time survivors are kept young at all. Holding one
  /// back costs a second copy, which only pays when it then dies before
  /// the next collection; a program building one large structure that
  /// lives on would copy almost everything twice for nothing. So the
  /// heap watches what becomes of its survivors (see
  /// `decide_aging`) and stops aging while most of them survive again.
  /// It starts off, and the first try comes after `AGING_PROBE_MIN`
  /// collections: a program too short to reach that many has no major
  /// collection to save.
  aging: bool,
  /// Set until the first minor collection brought on by the young
  /// budget has run; one that has to promote everything, for a major
  /// collection or for the JIT, does not count. That one keeps its
  /// survivors young whatever `aging` says: it comes while the young
  /// generation is still at its floor, before the budget has learned
  /// anything about the program, and what the program is building at
  /// that moment deserves the larger cycles that follow to die in
  /// rather than a straight trip to the old generation. Its survivors
  /// are not a judgement on aging either, since they were kept for a
  /// different reason.
  first_cycle: bool,
  /// How many survivors the collection in progress is judging: the ones
  /// the previous collection kept young.
  judged_survivors: usize,
  /// How many of those this collection found still reachable.
  survivors_kept: usize,
  /// Collections run since aging was switched off, and how many to run
  /// before trying it again. See `decide_aging`.
  cycles_without_aging: u32,
  aging_probe_interval: u32,
  /// Aging is on for one cycle as a try rather than because it paid.
  aging_probe: bool,
}

/// The shortest and longest gap, in minor collections, between tries at
/// aging while it is off. A try that finds aging still not worth it
/// doubles the gap, and one that finds it worth it resets it.
const AGING_PROBE_MIN: u32 = 8;
const AGING_PROBE_MAX: u32 = 1024;

/// How many field cells one young field arena chunk holds. A class
/// with more fields than this gets an owned buffer instead.
const FIELD_ARENA_CHUNK_CELLS: usize = 64 * 1024;

/// One fixed-capacity block of nursery `GcBox` storage; the young
/// generation's counterpart to `GcChunk`, deliberately a separate,
/// leaner type: nursery objects are never individually freed or
/// reused mid-cycle (every survivor is copied OUT, every non-survivor
/// dies with the whole chunk reset at once: see `reset_nursery`),
/// so there's no need for `GcChunk`'s own `free`-list/`live_count`
/// bookkeeping here at all.
struct NurseryChunk {
  slots: YoungSlots,
}

impl NurseryChunk {
  fn new() -> Self {
    Self {
      slots: YoungSlots::new(),
    }
  }
}

/// Bytes in one young chunk: 2 MB, the huge page size on x86-64 and on
/// arm64 with 4 KB pages.
const YOUNG_CHUNK_BYTES: usize = 2 << 20;
const YOUNG_CHUNK_SLOTS: usize = YOUNG_CHUNK_BYTES / std::mem::size_of::<GcBox>();
const _: () = assert!(YOUNG_CHUNK_BYTES % std::mem::size_of::<GcBox>() == 0);

/// The buffer behind a `NurseryChunk`: room for `YOUNG_CHUNK_SLOTS`
/// boxes, the first `len` of them initialized, the way a `Vec` keeps
/// its elements. It never grows, so a box's address holds for as long
/// as the chunk does.
///
/// On Linux each buffer is a mapping of its own, aligned to its size
/// and marked for transparent huge pages. Eden is written front to back
/// every cycle and survivors are packed in behind each other, so these
/// pages are always full, and one huge page saves the 512 faults and
/// 512 TLB entries that ordinary pages would cost. The request is
/// advisory: with huge pages set to `never`, or disabled for the
/// process, the buffer gets ordinary pages. Being its own mapping, it
/// goes straight back to the system when the chunk is dropped, and the
/// huge page marking never reaches memory the allocator hands out for
/// anything else. Other systems take the buffer from the global
/// allocator.
struct YoungSlots {
  ptr: std::ptr::NonNull<GcBox>,
  len: usize,
}

impl YoungSlots {
  fn new() -> Self {
    Self {
      ptr: Self::map(),
      len: 0,
    }
  }

  fn len(&self) -> usize {
    self.len
  }

  fn capacity(&self) -> usize {
    YOUNG_CHUNK_SLOTS
  }

  /// The start of the buffer, good for every slot up to `capacity`,
  /// written or not.
  fn as_mut_ptr(&mut self) -> *mut GcBox {
    self.ptr.as_ptr()
  }

  fn as_ptr(&self) -> *const GcBox {
    self.ptr.as_ptr()
  }

  /// # Safety
  ///
  /// `len` is at most `capacity`, and the first `len` slots hold
  /// initialized boxes.
  unsafe fn set_len(&mut self, len: usize) {
    debug_assert!(len <= YOUNG_CHUNK_SLOTS);
    self.len = len;
  }

  fn push(&mut self, gcbox: GcBox) {
    assert!(self.len < YOUNG_CHUNK_SLOTS, "young chunk overflow");
    // SAFETY: in bounds, checked above, and past every initialized box.
    unsafe { self.ptr.as_ptr().add(self.len).write(gcbox) };
    self.len += 1;
  }

  fn as_slice(&self) -> &[GcBox] {
    // SAFETY: the first `len` slots are initialized.
    unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
  }

  fn iter(&self) -> std::slice::Iter<'_, GcBox> {
    self.as_slice().iter()
  }

  fn last(&self) -> Option<&GcBox> {
    self.as_slice().last()
  }

  fn layout() -> std::alloc::Layout {
    std::alloc::Layout::array::<GcBox>(YOUNG_CHUNK_SLOTS).unwrap()
  }

  #[cfg(target_os = "linux")]
  fn map() -> std::ptr::NonNull<GcBox> {
    // mmap only promises page alignment, so map twice the size and keep
    // the aligned chunk inside it.
    let span = 2 * YOUNG_CHUNK_BYTES;
    let raw = unsafe {
      libc::mmap(
        std::ptr::null_mut(),
        span,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        -1,
        0,
      )
    };
    if raw == libc::MAP_FAILED {
      std::alloc::handle_alloc_error(Self::layout());
    }
    let start = raw as usize;
    let aligned = start.next_multiple_of(YOUNG_CHUNK_BYTES);
    let head = aligned - start;
    let tail = span - head - YOUNG_CHUNK_BYTES;
    // SAFETY: both trims lie inside the mapping just made and outside
    // the chunk kept.
    unsafe {
      if head > 0 {
        libc::munmap(raw, head);
      }
      if tail > 0 {
        libc::munmap((aligned + YOUNG_CHUNK_BYTES) as *mut libc::c_void, tail);
      }
      libc::madvise(
        aligned as *mut libc::c_void,
        YOUNG_CHUNK_BYTES,
        libc::MADV_HUGEPAGE,
      );
    }
    std::ptr::NonNull::new(aligned as *mut GcBox).unwrap()
  }

  /// # Safety
  ///
  /// `ptr` came from `map` and nothing uses the buffer afterwards.
  #[cfg(target_os = "linux")]
  unsafe fn unmap(ptr: std::ptr::NonNull<GcBox>) {
    unsafe { libc::munmap(ptr.as_ptr().cast(), YOUNG_CHUNK_BYTES) };
  }

  #[cfg(not(target_os = "linux"))]
  fn map() -> std::ptr::NonNull<GcBox> {
    let layout = Self::layout();
    let raw = unsafe { std::alloc::alloc(layout) };
    std::ptr::NonNull::new(raw.cast()).unwrap_or_else(|| std::alloc::handle_alloc_error(layout))
  }

  /// # Safety
  ///
  /// `ptr` came from `map` and nothing uses the buffer afterwards.
  #[cfg(not(target_os = "linux"))]
  unsafe fn unmap(ptr: std::ptr::NonNull<GcBox>) {
    unsafe { std::alloc::dealloc(ptr.as_ptr().cast(), Self::layout()) };
  }
}

impl Drop for YoungSlots {
  fn drop(&mut self) {
    // SAFETY: the first `len` slots are initialized and owned here, and
    // the buffer came from `map`.
    unsafe {
      std::ptr::drop_in_place(std::ptr::slice_from_raw_parts_mut(
        self.ptr.as_ptr(),
        self.len,
      ));
      Self::unmap(self.ptr);
    }
  }
}

/// Ceiling on the total bytes `Heap::field_storage_pool` keeps alive,
/// as a multiple of the young generation's own budget.
///
/// What the pool has to cover is one collection cycle's worth of dead
/// instances, and a cycle cannot free more than it allocated, so the
/// young budget is the natural bound: at one times the budget the pool
/// absorbs a whole cycle's churn of a single shape without ever
/// reaching `malloc`. Two times rather than one so a cycle whose
/// survivors and casualties overlap in time still lands inside it.
///
/// Bounding the retained BYTES rather than a buffer count per size
/// class is what ties the ceiling to the workload: a program churning
/// millions of four-field instances per cycle and one churning a
/// handful of thirty-field ones both want the same answer, and only a
/// byte total gives it to them. Past the ceiling a freed buffer is
/// dropped for real rather than hoarded, the same "retain some, drop
/// the rest" trade `retained_nursery_chunks` makes for nursery
/// chunks.
const FIELD_STORAGE_POOL_BUDGET_FACTOR: usize = 2;

/// How many field counts `FieldStoragePool` serves from its direct,
/// index-addressed free lists (`0..FIELD_STORAGE_DIRECT_CLASSES`);
/// anything larger falls back to `FieldStoragePool::overflow`. Covers
/// essentially every real class; a type with more than 32 instance
/// fields is rare, and the fallback is only slower, never wrong.
const FIELD_STORAGE_DIRECT_CLASSES: usize = 33;

/// Recycled `FieldStorage` buffers, ready to hand straight back to the
/// next instance of any class with the same field count.
///
/// The direct classes are **intrusive singly-linked free lists**: a
/// buffer sitting in the pool is dead memory, so the link to the next
/// free buffer is stored in its own first cell rather than in any
/// side table. Popping one is a load, a store, and a decrement, with
/// no hashing and no `Vec`; which is the point. This is on the path
/// of every single instance allocation, and it is meant to be
/// reproducible directly as generated machine code (`#[repr(C)]`, and
/// `heads` first, so a head slot is reachable at a compile-time-known
/// offset plus `field_count * 8`).
///
/// `pooled_bytes` exists only to enforce the retention ceiling, which
/// an intrusive list cannot answer by itself.
///
/// Field count 0 is never pooled: `FieldStorage::new(0)` allocates
/// nothing at all (an empty `Box<[T]>` is a dangling pointer), so
/// there is no buffer to recycle and nowhere to put a link.
#[repr(C)]
struct FieldStoragePool {
  heads: [*mut Cell<Value>; FIELD_STORAGE_DIRECT_CLASSES],
  /// Field counts at or beyond `FIELD_STORAGE_DIRECT_CLASSES` fall back
  /// to a hash map; not worth a dedicated array slot for shapes this
  /// large and rare.
  overflow: FxHashMap<usize, Vec<*mut Cell<Value>>>,
  /// Total bytes of buffer currently held across every size class.
  pooled_bytes: usize,
}

impl Default for FieldStoragePool {
  fn default() -> Self {
    Self::new()
  }
}

impl FieldStoragePool {
  fn new() -> Self {
    FieldStoragePool {
      heads: [std::ptr::null_mut(); FIELD_STORAGE_DIRECT_CLASSES],
      overflow: FxHashMap::default(),
      pooled_bytes: 0,
    }
  }

  /// Pops a recycled buffer of exactly `len` cells, or `None`.
  /// Every cell of the returned buffer is `Value::nil()`, upholding
  /// `FieldStorage::new`'s postcondition; including the first, which
  /// `give` overwrote with the free-list link.
  fn take(&mut self, len: usize) -> Option<*mut Cell<Value>> {
    if len <= INLINE_FIELDS {
      return None;
    }
    if len < FIELD_STORAGE_DIRECT_CLASSES {
      let head = self.heads[len];
      if head.is_null() {
        return None;
      }
      // SAFETY: `give` stored the next-free pointer in cell 0 of this
      // very buffer, which it owns exclusively while pooled.
      let next = unsafe { *(head as *const *mut Cell<Value>) };
      self.heads[len] = next;
      self.pooled_bytes = self.pooled_bytes.saturating_sub(Self::buffer_bytes(len));
      unsafe { (*head).set(Value::nil()) };
      return Some(head);
    }
    let list = self.overflow.get_mut(&len)?;
    let ptr = list.pop()?;
    self.pooled_bytes = self.pooled_bytes.saturating_sub(Self::buffer_bytes(len));
    Some(ptr)
  }

  /// What one buffer of `len` cells actually costs to hold.
  #[inline]
  fn buffer_bytes(len: usize) -> usize {
    len * std::mem::size_of::<Cell<Value>>()
  }

  /// Returns a dead instance's buffer to the pool. `false` means the
  /// pool declined it (size class full, or not poolable) and the
  /// caller still owns the allocation.
  ///
  /// Every cell must already be `Value::nil()` on entry; cell 0 is
  /// then repurposed as the free-list link, and `take` restores it.
  fn give(&mut self, ptr: *mut Cell<Value>, len: usize, budget: usize) -> bool {
    if ptr.is_null() || len <= INLINE_FIELDS {
      return false;
    }
    let bytes = Self::buffer_bytes(len);
    if self.pooled_bytes + bytes > budget {
      return false;
    }
    if len < FIELD_STORAGE_DIRECT_CLASSES {
      // SAFETY: this buffer is dead and exclusively owned from here
      // until `take` hands it back out, so its first cell is free
      // storage. `Cell<Value>` is 8 bytes, exactly a pointer.
      unsafe { *(ptr as *mut *mut Cell<Value>) = self.heads[len] };
      self.heads[len] = ptr;
      self.pooled_bytes += bytes;
      return true;
    }
    self.overflow.entry(len).or_default().push(ptr);
    self.pooled_bytes += bytes;
    true
  }
}

/// What one heap object costs in slot storage alone, before anything its
/// payload owns. Compiled code charges the young budget the same amount
/// the VM does.
pub(crate) const SLOT_BYTES: usize = std::mem::size_of::<GcBox>();

/// The bytes an instance with `count` fields keeps outside its slot. Up
/// to `INLINE_FIELDS` fields live inside the slot and cost nothing more.
pub(crate) const fn fields_outside_slot(count: usize) -> usize {
  if count > INLINE_FIELDS {
    count * std::mem::size_of::<Value>()
  } else {
    0
  }
}

/// The bytes a list of `len` elements keeps outside its slot. Up to
/// `list::INLINE_CAP` elements live inside the slot and cost nothing more.
pub(crate) const fn elements_outside_slot(len: usize) -> usize {
  if len > crate::vm::list::INLINE_CAP {
    len * std::mem::size_of::<Value>()
  } else {
    0
  }
}

/// Byte offsets of the `Heap` fields compiled code reads and writes;
/// combined with `vm::VM_HEAP_OFFSET` in `crate::jit`. See
/// `vm::VM_HEAP_OFFSET`'s own docs for why this is sound.
pub(crate) const HEAP_JIT_GC_NEEDED_OFFSET: usize = std::mem::offset_of!(Heap, jit_gc_needed);
pub(crate) const HEAP_NURSERY_CUR_OFFSET: usize = std::mem::offset_of!(Heap, nursery_cur);
pub(crate) const HEAP_NURSERY_END_OFFSET: usize = std::mem::offset_of!(Heap, nursery_end);
pub(crate) const HEAP_YOUNG_BYTES_ALLOCATED_OFFSET: usize =
  std::mem::offset_of!(Heap, young_bytes_allocated);
pub(crate) const HEAP_YOUNG_HEADER_OFFSET: usize = std::mem::offset_of!(Heap, young_header);
pub(crate) const HEAP_FINALIZE_CUR_OFFSET: usize = std::mem::offset_of!(Heap, finalize_cur);
pub(crate) const HEAP_FINALIZE_END_OFFSET: usize = std::mem::offset_of!(Heap, finalize_end);
pub(crate) const HEAP_FIELD_ARENA_CUR_OFFSET: usize = std::mem::offset_of!(Heap, field_arena_cur);
pub(crate) const HEAP_FIELD_ARENA_END_OFFSET: usize = std::mem::offset_of!(Heap, field_arena_end);

/// Frees every buffer still sitting in `field_storage_pool` when the
/// `Heap` itself is torn down (process exit; there's exactly one
/// `Heap` for the VM's whole life, so this runs once, not a hot path).
/// Without this, every pooled `*mut Cell<Value>` is just a raw pointer
/// with no owning Rust value anywhere; `Vec<*mut T>`'s own `Drop`
/// only frees the `Vec`'s OWN backing array, never what its pointers
/// point AT, so skipping this would be a genuine leak.
impl Drop for Heap {
  fn drop(&mut self) {
    // Direct classes: walk each intrusive free list, reading each
    // buffer's link out of its own first cell BEFORE that buffer is
    // handed to `FieldStorage`'s own `Drop`, which frees it.
    for len in 1..FIELD_STORAGE_DIRECT_CLASSES {
      let mut ptr = self.field_storage_pool.heads[len];
      while !ptr.is_null() {
        // SAFETY: cell 0 holds the next-free pointer (see
        // `FieldStoragePool::give`); read it before the free below.
        let next = unsafe { *(ptr as *const *mut Cell<Value>) };
        // SAFETY: produced by `into_raw_parts` on a `FieldStorage` of
        // exactly `len` cells, linked in at most once, and unreachable
        // from anywhere else by the time the `Heap` is being torn down
        //; so this is its one and only free.
        drop(unsafe { FieldStorage::from_raw_parts(ptr, len) });
        ptr = next;
      }
      self.field_storage_pool.heads[len] = std::ptr::null_mut();
    }
    for (&len, ptrs) in self.field_storage_pool.overflow.iter() {
      for &ptr in ptrs.iter() {
        // SAFETY: same argument as the direct classes above.
        drop(unsafe { FieldStorage::from_raw_parts(ptr, len) });
      }
    }
  }
}

impl Default for Heap {
  fn default() -> Self {
    Self::new()
  }
}

/// The size the young generation starts at and never shrinks below:
/// `ZURI_GC_NURSERY_MB` megabytes when that is set to a whole number
/// above zero, `Heap::YOUNG_FLOOR` otherwise. Read once per process, so
/// the main VM and every isolate share it.
fn nursery_floor() -> usize {
  static FLOOR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
  *FLOOR.get_or_init(|| {
    std::env::var("ZURI_GC_NURSERY_MB")
      .ok()
      .and_then(|mb| mb.trim().parse::<usize>().ok())
      .filter(|&mb| mb > 0)
      .map_or(Heap::YOUNG_FLOOR, |mb| mb.saturating_mul(1024 * 1024))
  })
}

/// The most the main VM's young generation grows to: one part in
/// `Heap::YOUNG_CEILING_SHARE` of the memory this process may use, no
/// more than `Heap::YOUNG_CEILING_MAX`, rounded down to a power of two,
/// and never below the floor. The memory figure is the machine's, or a
/// container's or job's limit when that is lower; where the platform
/// reports none, `Heap::YOUNG_CEILING_UNKNOWN` stands in for it. Worked
/// out once per process, since compiled code carries the ceiling as a
/// constant.
///
/// Rounding keeps the ceilings machines end up with to a handful of
/// sizes, so a program collects at the same points on machines whose
/// memory differs a little, and it lines cycles up with the structures
/// programs build in powers of two: balanced trees, divide and conquer,
/// containers that double.
fn nursery_ceiling() -> usize {
  static CEILING: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
  *CEILING.get_or_init(|| {
    let ceiling = crate::modules::os_util::sysinfo::memory_limit().map_or(
      Heap::YOUNG_CEILING_UNKNOWN,
      |bytes| {
        let share = bytes / Heap::YOUNG_CEILING_SHARE;
        usize::try_from(share).unwrap_or(usize::MAX)
      },
    );
    let ceiling = ceiling.min(Heap::YOUNG_CEILING_MAX).max(1);
    let rounded = 1usize << (usize::BITS - 1 - ceiling.leading_zeros());
    rounded.max(nursery_floor())
  })
}

impl Heap {
  /// Floor for `next_gc`; keeps a small/short-lived program from
  /// triggering a collection after every third allocation.
  const MIN_NEXT_GC: usize = 16 * 1024 * 1024;
  /// After a sweep, the next major collection is scheduled at this
  /// multiple of the OLD generation's surviving size (see
  /// `needs_major_gc`); so it directly sets how much dead-but-
  /// promoted garbage the old generation may accumulate before being
  /// swept again, and therefore trades peak RSS against major-GC
  /// frequency.
  ///
  /// 1.25 rather than a looser 1.5: once `needs_major_gc` stopped
  /// firing on every cycle, that extra slack bought little wall-clock
  /// for a real jump in peak RSS; not worth it.
  const GC_HEAP_GROW_FACTOR: f32 = 1.25;
  /// The young generation's default floor: the budget it starts with,
  /// and the one a program whose young objects die young keeps for its
  /// whole run. Small enough that a burst of short-lived garbage never
  /// costs much resident memory. `ZURI_GC_NURSERY_MB` replaces it.
  const YOUNG_FLOOR: usize = 16 * 1024 * 1024;

  /// The main VM's young generation grows to at most this fraction of
  /// the memory the process may use, one part in a hundred. A program
  /// that builds large structures which outlive one small cycle, only to
  /// drop them a little later, grows its budget towards the ceiling so
  /// they can still die young instead of being copied into the old
  /// generation and swept by full collections. See `nursery_ceiling`.
  const YOUNG_CEILING_SHARE: u64 = 100;
  /// However much memory the machine has, the ceiling stops here.
  const YOUNG_CEILING_MAX: usize = 320 * 1024 * 1024;
  /// The ceiling on a platform that reports no memory figure at all.
  const YOUNG_CEILING_UNKNOWN: usize = 128 * 1024 * 1024;

  /// The most an isolate's young generation grows to, when the main VM's
  /// ceiling is not already lower.
  ///
  /// Every isolate carries its own young generation, so the main VM's
  /// ceiling is not a ceiling on one program's young generation but on
  /// each of them: a server running eight workers could reach eight
  /// times it before anything is collected, and resident memory would
  /// follow. Isolates are there to run work concurrently, which is the
  /// shape of program a large young generation buys the least for, so
  /// they grow to a smaller one.
  const ISOLATE_YOUNG_CEILING: usize = 32 * 1024 * 1024;

  /// A minor collection that collected at least this share of the
  /// cycle's young bytes leaves the budget as it is. Collecting less
  /// grows it by this share over the share collected: twice as large at
  /// a quarter collected, four times at an eighth, and straight to the
  /// ceiling when next to nothing died.
  const YOUNG_HOLD_COLLECTED: f64 = 0.5;
  /// A cycle that took at least this long to fill its budget belongs to
  /// a program allocating too slowly to need that much room, so the
  /// budget halves, down to the floor, and the memory behind it goes
  /// back. A program that allocates quickly never shrinks, which spares
  /// it from giving memory back only to fault it in again.
  const YOUNG_SLOW_FILL: std::time::Duration = std::time::Duration::from_secs(1);

  pub fn new() -> Self {
    Self::with_young_ceiling(nursery_ceiling())
  }

  /// A heap for an isolate, whose young generation grows to a smaller
  /// ceiling: see `ISOLATE_YOUNG_CEILING`.
  pub fn new_for_isolate() -> Self {
    Self::with_young_ceiling(nursery_ceiling().min(Self::ISOLATE_YOUNG_CEILING))
  }

  /// A floor set above the ceiling raises the ceiling to match, so the
  /// young generation then keeps that one size.
  fn with_young_ceiling(ceiling: usize) -> Self {
    let young_floor = nursery_floor();
    let young_ceiling = ceiling.max(young_floor);
    let young_offset = young_ceiling - young_floor;
    Heap {
      chunks: Vec::new(),
      candidates: Vec::new(),
      old_bytes: 0,
      next_gc: Self::MIN_NEXT_GC,
      live_after_collection: 0,
      young_ceiling,
      young_floor,
      young_budget: young_floor,
      young_offset,
      cycle_start: std::time::Instant::now(),
      young_carried: 0,
      young_bytes_allocated: young_offset,
      jit_gc_needed: false,
      nursery_chunks: Vec::new(),
      nursery_fill_idx: 0,
      nursery_cur: std::ptr::null_mut(),
      nursery_end: std::ptr::null_mut(),
      field_storage_pool: FieldStoragePool::new(),
      interned_strings: FxHashMap::default(),
      young_epoch: 1,
      young_header: Self::young_header_for(1),
      old_live_count: 0,
      promoted_count: 0,
      promoted_bytes: 0,
      finalize_buf: Vec::new(),
      finalize_cur: std::ptr::null_mut(),
      finalize_end: std::ptr::null_mut(),
      field_arena_chunks: Vec::new(),
      field_arena_idx: 0,
      field_arena_cur: std::ptr::null_mut(),
      field_arena_end: std::ptr::null_mut(),
      survivor_chunks: Vec::new(),
      survivor_next: Vec::new(),
      survivor_spare: Vec::new(),
      survivor_count: 0,
      survivor_bytes: 0,
      survivor_finalize: Vec::new(),
      promote_all: false,
      aging: false,
      first_cycle: true,
      judged_survivors: 0,
      survivors_kept: 0,
      cycles_without_aging: 0,
      aging_probe_interval: AGING_PROBE_MIN,
      aging_probe: false,
    }
  }

  /// The epoch after `epoch`. 0 is never a live epoch, so the count
  /// goes from `u32::MAX` straight back to 1.
  const fn next_epoch(epoch: u32) -> u32 {
    if epoch == u32::MAX { 1 } else { epoch + 1 }
  }

  /// Can the minor collection about to run keep anything young? When it
  /// cannot, every reachable young object ends up old, and nothing it
  /// scans can be left pointing into the young generation.
  pub(crate) fn keeps_survivors(&self) -> bool {
    (self.aging || self.first_cycle) && !self.promote_all
  }

  /// Makes the next minor collection promote every reachable young
  /// object rather than keeping first-time survivors young, and clears
  /// that again. See `VM::collect_minor_promoting_all`.
  pub(crate) fn set_promote_all(&mut self, on: bool) {
    self.promote_all = on;
  }

  /// The first header word of a young box born in `epoch`: `live` in
  /// the low byte (`marked`, `generation` and `remembered` all zero,
  /// which is `Generation::Young`) and the epoch in `chunk_idx`.
  const fn young_header_for(epoch: u32) -> u64 {
    1 | ((epoch as u64) << 32)
  }

  #[inline]
  /// Calls `visit` once for every live function prototype on the heap,
  /// in both generations. Used where something happens once, never on a
  /// hot path: the JIT coverage dump at exit, and an extension replacing
  /// a method.
  pub fn for_each_function(&self, mut visit: impl FnMut(&ObjFunction)) {
    for chunk in self.chunks.iter().flatten() {
      for gcbox in chunk.slots.iter() {
        if !gcbox.live.get() {
          continue;
        }
        if let Obj::Func(proto) = &gcbox.obj {
          visit(proto);
        }
      }
    }

    for chunk in self
      .nursery_chunks
      .iter()
      .chain(self.survivor_chunks.iter())
    {
      for gcbox in chunk.slots.iter() {
        if gcbox.chunk_idx != self.young_epoch {
          continue;
        }
        if let Obj::Func(proto) = &gcbox.obj {
          visit(proto);
        }
      }
    }
  }

  pub fn bytes_allocated(&self) -> usize {
    self.old_bytes + self.young_bytes()
  }

  /// The live heap as the last full collection left it, in the same
  /// units as `bytes_allocated`.
  pub(crate) fn live_after_collection(&self) -> usize {
    self.live_after_collection
  }

  #[inline]
  pub fn next_gc(&self) -> usize {
    self.next_gc
  }

  pub fn object_count(&self) -> usize {
    self.old_live_count + self.young_objects()
  }

  /// Objects in the young generation: those carried from the last cycle
  /// and one for every nursery slot filled since. Every chunk before the
  /// active one is full and every one after it is empty, and the active
  /// chunk's length is only brought up to date when the nursery moves
  /// on, so its cursor says how far it is filled.
  fn young_objects(&self) -> usize {
    let mut filled = 0;
    for (i, chunk) in self.nursery_chunks.iter().enumerate() {
      filled += if i == self.nursery_fill_idx && !self.nursery_cur.is_null() {
        // SAFETY: `nursery_cur` was derived from this chunk's buffer by
        // `refill_nursery` and only ever bumped forward within it.
        unsafe { self.nursery_cur.offset_from(chunk.slots.as_ptr()) as usize }
      } else {
        chunk.slots.len()
      };
    }
    self.young_carried + filled
  }

  /// Bytes allocated into the young generation this cycle.
  #[inline]
  fn young_bytes(&self) -> usize {
    self.young_bytes_allocated - self.young_offset
  }

  /// Live bytes outside the nursery.
  #[inline]
  pub fn old_bytes_allocated(&self) -> usize {
    self.old_bytes
  }

  /// Has the OLD generation grown enough since the last collection that
  /// the VM should pause and run a full (major) collection before
  /// allocating further?
  ///
  /// Deliberately measured against `old_bytes_allocated` rather than
  /// total `bytes_allocated`, which is what makes this collector
  /// generational in practice and not just in structure. Nursery
  /// allocation walks the total up continuously, so a total-based
  /// threshold is really a threshold on ALLOCATION RATE; and since
  /// `run_until`'s safepoint checks this before `needs_minor_gc`, the
  /// major collection would win every race, running a full mark and
  /// sweep of the whole old generation on a schedule that has nothing
  /// to do with whether the old generation actually grew. On an
  /// allocation-heavy workload that means nearly every collection ends
  /// up major, sweeping a huge live old generation to free almost
  /// nothing.
  ///
  /// Against the old generation instead, the two thresholds finally
  /// describe two different things: the young budget bounds how much
  /// garbage the nursery accumulates between cheap minor cycles, and
  /// this bounds how far the genuinely long-lived set may grow between
  /// expensive full ones.
  #[inline]
  pub fn needs_major_gc(&self) -> bool {
    self.old_bytes_allocated() > self.next_gc
  }

  /// Has the young generation grown enough that a cheap minor
  /// collection is worth running? Checked far more often than
  /// `needs_major_gc`: see `YOUNG_FLOOR`.
  #[inline]
  pub fn update_jit_gc_needed(&mut self) {
    self.jit_gc_needed = self.needs_minor_gc() || self.needs_major_gc();
  }

  #[inline]
  pub fn needs_minor_gc(&self) -> bool {
    self.young_bytes_allocated > self.young_ceiling
  }

  /// What compiled code compares the young count against, which stays
  /// the same for the heap's whole life: see `young_offset`.
  #[inline]
  pub fn young_ceiling(&self) -> usize {
    self.young_ceiling
  }

  #[inline]
  fn gcbox_of(ptr: *const Obj) -> *const GcBox {
    let offset = std::mem::offset_of!(GcBox, obj);
    // SAFETY: every `*const Obj` reachable from a Value was produced by
    // `alloc`, above, from the `obj` field of a real `GcBox`.
    unsafe { (ptr as *const u8).sub(offset) as *const GcBox }
  }

  /// Is the object behind `ptr` currently in the young generation?
  /// A cheap, read-only peek; unlike `forward_or_promote`, this
  /// never relocates anything, just answers the question. Used by
  /// `VM::ensure_stable_for_compiled_entry` to decide, before paying
  /// for a full minor collection, whether one is even needed.
  #[inline]
  pub(crate) fn is_young(ptr: *const Obj) -> bool {
    let gcbox = unsafe { &*Self::gcbox_of(ptr) };
    gcbox.generation.get() == Generation::Young
  }

  /// Whether the object behind `ptr` is one this heap still holds: an
  /// old object no sweep has reclaimed, or a young one allocated since
  /// the last minor collection. Reads only the box header, so it is safe
  /// on a box the heap has reclaimed but not on memory it has handed back
  /// to the allocator.
  #[cfg(debug_assertions)]
  pub(crate) fn holds(&self, ptr: *const Obj) -> bool {
    let gcbox = unsafe { &*Self::gcbox_of(ptr) };
    match gcbox.generation.get() {
      Generation::Young => gcbox.chunk_idx == self.young_epoch && !gcbox.marked.get(),
      Generation::Old => gcbox.live.get(),
    }
  }

  /// Mark the object behind `ptr` reachable this cycle. Returns true
  /// the FIRST time (caller should walk its children), false on repeat
  /// visits; same contract the old HashSet-based version had.
  pub(crate) fn mark_object(ptr: *const Obj) -> bool {
    let gcbox = unsafe { &*Self::gcbox_of(ptr) };
    // Already reclaimed, so there is nothing here to keep alive and, more
    // to the point, nothing safe to read: returning true would send the
    // caller off to walk a freed `Obj`'s children and push whatever those
    // bytes happen to look like onto the mark worklist.
    //
    // A major collection empties the nursery before it marks anything,
    // so a young box seen here is always one of those dead pointers.
    if gcbox.generation.get() == Generation::Young || !gcbox.live.get() {
      return false;
    }
    !gcbox.marked.replace(true)
  }

  /// Rough size in bytes attributed to one heap object, used only to
  /// decide *when* to collect; not an exact accounting (e.g. a
  /// `BigInt`'s own heap limbs aren't sized individually), just enough
  /// to make `next_gc` track real memory pressure instead of raw object
  /// count.
  fn approx_size(obj: &Obj) -> usize {
    use std::mem::size_of;
    SLOT_BYTES
      + match obj {
        Obj::Str(string) => match string.rope_parts() {
          Some(_) => 0,
          None => string.flat_text().len(),
        },
        Obj::Bytes(b) => b.borrow().len(),
        Obj::BigInt(x) => size_of::<BigInt>() + x.bits() as usize,
        Obj::List(items) => elements_outside_slot(items.borrow().len()),
        Obj::Dict(storage) => {
          let s = storage.borrow();
          s.entries.len() * (size_of::<(Value, Value)>() + size_of::<usize>() * 2)
        },
        Obj::Func(f) => {
          size_of::<ObjFunction>()
            + f.chunk.code.len() * size_of::<crate::vm::chunk::Instr>()
            + f.chunk.constants.len() * size_of::<Value>()
            + f.upvalues.len() * size_of::<Value>()
        },
        Obj::BoundMethod(_) => size_of::<ObjBoundMethod>(),
        Obj::Closure(c) => {
          if c.upvalues.spilled() {
            c.upvalues.len() * size_of::<Value>()
          } else {
            0
          }
        },
        Obj::Upvalue(_) => 0,
        Obj::Native(_) => 0,
        Obj::Class(c) => {
          let c = c.borrow();
          size_of::<ObjClass>()
            + c.methods.len() * 64
            + c.field_slots.len() * 32
            + c.static_slots.len() * 32
            + c.statics.len() * size_of::<Cell<Value>>()
        },
        Obj::Instance(i) => {
          if i.fields.is_inline() {
            0
          } else {
            i.fields.len() * size_of::<Cell<Value>>()
          }
        },
        Obj::Module(m) => {
          let m = m.borrow();
          size_of::<ObjModule>() + m.namespace.slots.len() * (size_of::<Cell<Value>>() + 32)
        },
        Obj::ModuleBinding(_) => size_of::<ObjModuleBinding>(),
        Obj::Range { .. } => 0,
        Obj::File(_) => size_of::<FileHandle>(),
        Obj::Ptr(_) => size_of::<ObjPtr>(),
      }
  }

  /// Every new object is born here: a plain bump-push into the
  /// nursery's current chunk (a fresh one appended whenever the last
  /// one is full: see `NurseryChunk`'s own docs on why this never
  /// needs to reallocate an EXISTING chunk's buffer, so every `Value`
  /// already handed out stays valid no matter how much more gets
  /// allocated afterward). Old-generation allocation only happens
  /// indirectly, via `promote_into_old`, when a minor collection finds
  /// this object still reachable.
  fn alloc(&mut self, obj: Obj) -> Value {
    let size = Self::approx_size(&obj);
    self.alloc_sized(obj, size)
  }

  /// `alloc` for a caller that ALREADY knows the object's accounted
  /// size, skipping `approx_size`'s 17-arm match entirely.
  ///
  /// `size` must equal what `approx_size` would return for `obj` --
  /// it feeds `young_bytes_allocated` and therefore
  /// GC scheduling, so a wrong value skews collection timing (it is
  /// not a memory-safety input). Worth having because instance
  /// allocation, the hottest allocation site on object-oriented code,
  /// knows the answer as a plain multiply from `field_count`, while
  /// `approx_size` would re-derive it by matching the variant and
  /// re-reading the field slice's length.
  fn alloc_sized(&mut self, obj: Obj, size: usize) -> Value {
    if self.nursery_cur == self.nursery_end {
      self.refill_nursery();
    }
    let finalize = Self::needs_finalizer(&obj);

    // SAFETY: `refill_nursery` above guarantees `nursery_cur` now
    // points at a real, uninitialized, in-bounds slot of the active
    // chunk's buffer, and that buffer never reallocates for the
    // chunk's whole lifetime (see `NurseryChunk`'s own docs), so this
    // write cannot invalidate any pointer already handed out.
    let slot = self.nursery_cur;
    self.nursery_cur = unsafe { slot.add(1) };
    self.young_bytes_allocated += size;
    self.update_jit_gc_needed();

    unsafe {
      std::ptr::write(
        slot,
        GcBox {
          live: Cell::new(true),
          marked: Cell::new(false),
          obj,
          generation: Cell::new(Generation::Young),
          remembered: Cell::new(false),
          list_next: Cell::new(std::ptr::null()),
          chunk_idx: self.young_epoch,
        },
      );
      if finalize {
        self.register_finalizer(slot);
      }
      Value::obj(&(*slot).obj as *const Obj)
    }
  }

  /// Does `obj` own memory outside the heap that has to be released
  /// when it dies young? Everything else can be forgotten along with
  /// its nursery slot.
  ///
  /// A list always answers yes, even while its elements fit inline:
  /// it may spill to a buffer of its own later, and nothing re-asks
  /// this question then.
  fn needs_finalizer(obj: &Obj) -> bool {
    match obj {
      Obj::Str(string) => string.owns_memory(),
      Obj::Closure(c) => c.upvalues.spilled(),
      Obj::Instance(i) => i.fields.owns_buffer(),
      Obj::Range { .. } | Obj::Upvalue(_) | Obj::BoundMethod(_) | Obj::Native(_) => false,
      Obj::Bytes(_)
      | Obj::BigInt(_)
      | Obj::List(_)
      | Obj::Dict(_)
      | Obj::Func(_)
      | Obj::Class(_)
      | Obj::File(_)
      | Obj::Module(_)
      | Obj::ModuleBinding(_)
      | Obj::Ptr(_) => true,
    }
  }

  /// Records a young box on the finalization list: see `finalize_buf`.
  #[inline]
  fn register_finalizer(&mut self, gcbox: *const GcBox) {
    if self.finalize_cur == self.finalize_end {
      self.grow_finalize_list();
    }
    // SAFETY: `grow_finalize_list` leaves at least one free entry
    // between the cursor and the end of `finalize_buf`'s buffer.
    unsafe {
      *self.finalize_cur = gcbox;
      self.finalize_cur = self.finalize_cur.add(1);
    }
  }

  /// How many entries the finalization list holds this cycle.
  fn finalize_len(&self) -> usize {
    if self.finalize_cur.is_null() {
      return 0;
    }
    // SAFETY: the cursor was derived from `finalize_buf`'s buffer and
    // only ever moves forward within it.
    unsafe { self.finalize_cur.offset_from(self.finalize_buf.as_ptr()) as usize }
  }

  /// Makes room on the finalization list, keeping what is already on it.
  /// Called by `register_finalizer` and by the slow path of compiled
  /// code's inline list allocation.
  #[cold]
  #[inline(never)]
  pub(crate) fn grow_finalize_list(&mut self) {
    let len = self.finalize_len();
    let wanted = (len * 2).max(1024);
    // SAFETY: the first `len` entries were written through the cursor;
    // exposing them lets `reserve` carry them over, and they are plain
    // pointers with nothing to drop.
    unsafe { self.finalize_buf.set_len(len) };
    self.finalize_buf.reserve(wanted - len);
    let base = self.finalize_buf.as_mut_ptr();
    let cap = self.finalize_buf.capacity();
    unsafe {
      self.finalize_buf.set_len(0);
      self.finalize_cur = base.add(len);
      self.finalize_end = base.add(cap);
    }
  }

  /// Field cells for a young instance with `len` fields, taken from the
  /// young field arena and set to `nil`. `None` when `len` is larger
  /// than one arena chunk, in which case the instance owns its buffer.
  fn arena_fields(&mut self, len: usize) -> Option<*mut Cell<Value>> {
    if len > FIELD_ARENA_CHUNK_CELLS {
      return None;
    }
    // Both cursors point into the same arena chunk, or are both null,
    // which reads as no room left.
    let room = (self.field_arena_end as usize - self.field_arena_cur as usize)
      / std::mem::size_of::<Cell<Value>>();
    if room < len {
      self.refill_field_arena();
    }
    let cells = self.field_arena_cur;
    // SAFETY: `refill_field_arena` leaves a whole chunk free, which is
    // at least `len` cells.
    unsafe {
      self.field_arena_cur = cells.add(len);
      for i in 0..len {
        (*cells.add(i)).set(Value::nil());
      }
    }
    Some(cells)
  }

  /// Moves the field arena's cursor to the next chunk, reusing one kept
  /// from an earlier cycle when there is one. Also the slow path of
  /// compiled code's inline instance allocation.
  #[cold]
  #[inline(never)]
  pub(crate) fn refill_field_arena(&mut self) {
    if !self.field_arena_cur.is_null() {
      self.field_arena_idx += 1;
    }
    if self.field_arena_idx >= self.field_arena_chunks.len() {
      let chunk = vec![Cell::new(Value::nil()); FIELD_ARENA_CHUNK_CELLS].into_boxed_slice();
      self.field_arena_chunks.push(chunk);
    }
    let chunk = &mut self.field_arena_chunks[self.field_arena_idx];
    let base = chunk.as_mut_ptr();
    self.field_arena_cur = base;
    self.field_arena_end = unsafe { base.add(chunk.len()) };
  }

  /// Field storage for a young instance: inline when it fits, on loan
  /// from the field arena otherwise, and owned only for a class too
  /// large for an arena chunk.
  fn young_field_storage(&mut self, len: usize) -> FieldStorage {
    if len <= INLINE_FIELDS {
      return FieldStorage::new(len);
    }
    match self.arena_fields(len) {
      // SAFETY: `arena_fields` just set all `len` cells to nil, and
      // they stay valid until the next minor collection, which either
      // promotes this instance (copying them out) or finds it dead.
      Some(cells) => unsafe { FieldStorage::borrowed(cells, len) },
      None => self.take_field_storage(len),
    }
  }

  /// `alloc`'s slow path: the active chunk is full (or there isn't one
  /// yet), so publish its final length and move the cursor to a chunk
  /// with room.
  ///
  /// Walks forward from `nursery_fill_idx` rather than jumping to
  /// `nursery_chunks.last()`: `reset_nursery` retains a batch of
  /// already-allocated, now-empty chunks (see
  /// `retained_nursery_chunks`) for exactly this loop to bump-
  /// allocate back into with zero new `malloc` calls, and `.last()`
  /// would skip straight past all of them to allocate a brand new one,
  /// defeating the point of retaining them.
  #[cold]
  #[inline(never)]
  fn refill_nursery(&mut self) {
    self.sync_active_chunk_len();
    while self.nursery_fill_idx < self.nursery_chunks.len()
      && self.nursery_chunks[self.nursery_fill_idx].slots.len()
        >= self.nursery_chunks[self.nursery_fill_idx].slots.capacity()
    {
      self.nursery_fill_idx += 1;
    }
    if self.nursery_fill_idx >= self.nursery_chunks.len() {
      self.nursery_chunks.push(NurseryChunk::new());
    }
    // Read AFTER any push above: growing the outer `Vec` relocates the
    // `NurseryChunk` headers, though never any chunk's own buffer.
    let chunk = &mut self.nursery_chunks[self.nursery_fill_idx];
    let base = chunk.slots.as_mut_ptr();
    let len = chunk.slots.len();
    let cap = chunk.slots.capacity();
    self.nursery_cur = unsafe { base.add(len) };
    self.nursery_end = unsafe { base.add(cap) };
  }

  /// Writes the active chunk's bump cursor back into the chunk's own
  /// length, making `slots.len()` correct again.
  ///
  /// Must run before ANYTHING iterates `nursery_chunks`; while a
  /// chunk is active its `slots.len()` is deliberately stale and the
  /// cursor is the truth (see `nursery_cur`). Idempotent, so callers
  /// may run it defensively.
  fn sync_active_chunk_len(&mut self) {
    if self.nursery_cur.is_null() {
      return;
    }
    let chunk = &mut self.nursery_chunks[self.nursery_fill_idx];
    let base = chunk.slots.as_mut_ptr();
    // SAFETY: `nursery_cur` was derived from this same buffer by
    // `refill_nursery` and only ever bumped forward within it.
    let len = unsafe { self.nursery_cur.offset_from(base) } as usize;
    debug_assert!(len <= chunk.slots.capacity());
    unsafe { chunk.slots.set_len(len) };
  }

  /// Allocates directly into OLD-generation storage, never the
  /// nursery; for object kinds that must NEVER move, because
  /// something outside the GC's own reach caches their address as a
  /// raw pointer with no relocation hook of its own. `ObjFunction` is
  /// the one real case today: `jit::codegen` bakes a compiled
  /// function's OWN prototype address as a machine-code IMMEDIATE
  /// (see `FuncCompiler`'s use of `self.proto as *const ObjFunction`)
  ///; once that's baked into installed machine code, there is no
  /// second chance to fix it up the way a `Value` sitting in a
  /// register or object field gets fixed up by `VM::collect_minor`.
  /// Since a function prototype is compiled once (into the enclosing
  /// chunk's constant pool: see `Instr::Closure`) and referenced
  /// for the rest of the program's life, it gains nothing from young-
  /// gen's fast bump-allocate/early-death optimization anyway, so
  /// skipping the nursery entirely costs nothing real.
  ///
  /// Unconditionally write-barriers the object it just created before
  /// returning it; NOT an optional safety margin. The usual "a
  /// freshly allocated object never needs a barrier for its own
  /// construction-time writes" exemption (see `write_barrier`'s own
  /// docs) relies specifically on the object being born Young, so
  /// that ANY of its fields still pointing at other young objects get
  /// found for free by the very next minor collection's normal
  /// root+worklist walk. An object born straight into the old
  /// generation gets NO such free pass: nothing walks an old object's
  /// children again after its own one-time promotion visit unless
  /// it's in the remembered set, and something created here via
  /// `alloc_old` was never promoted at all, so it never had that
  /// visit in the first place. A field set at construction time to a
  /// still-young value (`ObjFunction::globals_module`, pointing at a
  /// module that's often still Young at compile time, is the
  /// confirmed real case) would otherwise never get discovered and
  /// relocated at all.
  /// Queuing it into the remembered set right away is what gives it
  /// the SAME guarantee a young-born object gets automatically: its
  /// children get walked (via the remembered-set scan this time,
  /// instead of the promotion worklist) the very next minor collection.
  pub fn alloc_old(&mut self, obj: Obj) -> Value {
    let size = Self::approx_size(&obj);
    self.old_bytes += size;
    self.old_live_count += 1;
    self.update_jit_gc_needed();
    let gcbox_ptr = self.promote_into_old(obj);
    let obj_ptr = unsafe { &(*gcbox_ptr).obj as *const Obj };
    write_barrier(obj_ptr);
    Value::obj(obj_ptr)
  }

  /// Moves an already-computed `(size, obj)` pair; the payload of a
  /// young object a minor collection just found still reachable --
  /// directly into old-generation chunk storage. Exactly the
  /// candidate/free/new-chunk search `alloc` used to run for every
  /// object back when young and old shared the same storage, just
  /// parameterized on an already-known size/payload instead of
  /// computing them fresh, and tagging the result `Old` immediately
  /// rather than `Young`; a promoted object is never "young" for
  /// even one instant, since it only exists because it already
  /// survived a full minor collection.
  ///
  /// Deliberately does NOT touch the heap's byte or object counts: this
  /// object was already counted once, when `alloc` first created it
  /// in the nursery: relocating it during a collection isn't a new
  /// allocation event, so counting it again here would double-count
  /// every survivor.
  ///
  /// Returns the new `GcBox`'s address; for the caller
  /// (`forward_or_promote`) to record as this object's forwarding
  /// target and to walk its children from.
  fn promote_into_old(&mut self, obj: Obj) -> *const GcBox {
    loop {
      let Some(&idx) = self.candidates.last() else {
        break;
      };
      let Some(chunk) = self.chunks[idx].as_mut() else {
        self.candidates.pop();
        continue;
      };

      if let Some(ptr) = chunk.free.pop() {
        chunk.live_count += 1;
        // SAFETY: `ptr` was pushed by `sweep` only after this slot was
        // confirmed unreachable and its old contents dropped; nothing
        // else references it, so exclusive access here is sound.
        unsafe {
          (*ptr).live.set(true);
          (*ptr).marked.set(false);
          (*ptr).obj = obj;
          (*ptr).generation.set(Generation::Old);
          (*ptr).remembered.set(false);
          (*ptr).chunk_idx = idx as u32;
          (*ptr).list_next.set(std::ptr::null());
        }
        return ptr;
      }

      if chunk.slots.len() < chunk.slots.capacity() {
        chunk.slots.push(GcBox {
          live: Cell::new(true),
          marked: Cell::new(false),
          obj,
          generation: Cell::new(Generation::Old),
          remembered: Cell::new(false),
          list_next: Cell::new(std::ptr::null()),
          chunk_idx: idx as u32,
        });
        chunk.live_count += 1;
        return chunk.slots.last().unwrap();
      }

      // Neither a free slot nor spare capacity left; stale candidate.
      self.candidates.pop();
    }

    // No usable candidate; start a fresh chunk.
    let idx = self.chunks.len();
    let mut chunk = GcChunk {
      slots: Vec::with_capacity(CHUNK_SIZE),
      free: Vec::new(),
      live_count: 1,
    };
    chunk.slots.push(GcBox {
      live: Cell::new(true),
      marked: Cell::new(false),
      obj,
      generation: Cell::new(Generation::Old),
      remembered: Cell::new(false),
      list_next: Cell::new(std::ptr::null()),
      chunk_idx: idx as u32,
    });
    self.chunks.push(Some(chunk));
    let gcbox_ptr: *const GcBox = self.chunks[idx].as_ref().unwrap().slots.last().unwrap();
    self.candidates.push(idx);
    gcbox_ptr
  }

  /// Resolves ONE possibly-young pointer during a minor collection's
  /// copy phase: if `ptr` isn't currently `Young`, it's already old
  /// (or was already forwarded earlier THIS SAME cycle: see below)
  /// and needs no relocation, so it's returned unchanged. Otherwise:
  ///
  /// - If this exact object was already forwarded earlier in this
  ///   cycle (`marked`; repurposed here as "already forwarded", not
  ///   its usual mark-sweep meaning: see `GcBox::marked`'s sibling
  ///   docs), `list_next` (repurposed the same way as the forwarding
  ///   target) already holds its new address; every reference to the
  ///   SAME object converges on the SAME new copy this way, which is
  ///   what keeps pointer-identity semantics (`Value::equals`'s
  ///   pointer-equality cases) correct across a collection.
  /// - Otherwise, this is the FIRST reference to it found this cycle:
  ///   move its `Obj` payload out (a real, ownership-transferring
  ///   move via `ptr::read`; copying the bytes would leave the
  ///   nursery slot and the new slot both "owning" e.g. the same
  ///   `String`'s heap buffer, a double-free waiting to happen),
  ///   promote it into old-gen storage, mark the OLD slot forwarded,
  ///   and queue the new copy for `collect_minor`'s own worklist to
  ///   walk its children next.
  ///
  /// Called for every pointer a minor collection scans, most of which
  /// name old objects, so the test for that is inlined into the scan and
  /// only a young object pays for the call.
  #[inline(always)]
  pub(crate) fn forward_or_promote(
    &mut self,
    ptr: *const Obj,
    worklist: &mut Vec<*const Obj>,
  ) -> *const Obj {
    let gcbox = unsafe { &*Self::gcbox_of(ptr) };
    if gcbox.generation.get() != Generation::Young {
      return ptr;
    }
    self.forward_young(ptr, worklist)
  }

  /// `forward_or_promote` for a pointer to a young object.
  #[inline(never)]
  fn forward_young(&mut self, ptr: *const Obj, worklist: &mut Vec<*const Obj>) -> *const Obj {
    let gcbox_ptr = Self::gcbox_of(ptr) as *mut GcBox;
    let gcbox = unsafe { &*gcbox_ptr };
    // A box from an earlier nursery cycle. Its payload was either
    // reclaimed or moved out by a forwarding promotion (leaving a stub
    // whose `list_next` may since have been swept and recycled), and
    // neither is safe to follow. `generation` still reads `Young`, so
    // only the epoch tells it apart: without this the reclaimed case
    // would promote a corpse into the old generation for `Heap::sweep`
    // to drop a second time, a straight double free, and the forwarded
    // case would hand back a stale target for `walk_children_mut` to
    // read.
    if gcbox.chunk_idx != self.young_epoch {
      return ptr;
    }
    if gcbox.marked.get() {
      let new_gcbox = gcbox.list_next.get();
      return unsafe { &(*new_gcbox).obj };
    }
    // SAFETY: not yet forwarded (checked above), so `obj` hasn't been
    // read out yet; this takes ownership exactly once. Every future
    // reference to this SAME nursery slot takes the `marked` branch
    // above instead of reaching this read again.
    let mut moved = unsafe { std::ptr::read(&gcbox.obj) };
    // `ptr::read` copies the bytes out but does NOT erase the source
    //; without overwriting it right now, this slot would still look
    // like a perfectly valid `Obj` sharing ownership of the SAME
    // Rust-level allocations (a `String`'s buffer, a `Vec<Value>`'s
    // backing store, ...) the new promoted copy now legitimately owns.
    // `reset_nursery` skips `marked` slots when IT runs, but this
    // object might never see another minor collection before the
    // program exits (e.g. `VM::ensure_stable_for_compiled_entry`
    // promoting something out of cycle, in a short-lived program) --
    // at which point `Heap`'s own ordinary drop glue would run over
    // this slot with no idea it's already been moved from, a genuine
    // double-free. Writing a value that owns nothing here is what
    // makes EITHER of those eventual drops safe regardless of when
    // (or whether) they happen.
    // SAFETY: writes through a raw pointer derived straight from
    // `gcbox_ptr`, never through the shared `gcbox` reference above
    // (casting `&T` to `*mut T` and writing through THAT is UB even
    // when nothing else is aliasing it); `gcbox_ptr` itself is sound
    // to write through for the same reason every other GC-internal
    // mutation in this file is: collection-time access to a `GcBox` is
    // always effectively exclusive.
    unsafe {
      std::ptr::write(
        &mut (*gcbox_ptr).obj,
        Obj::Range {
          lower: 0.0,
          upper: 0.0,
          step: Cell::new(1.0),
        },
      );
    }
    // Fields on loan from the young field arena would vanish with it at
    // the end of this collection, so a survivor takes them with it.
    if let Obj::Instance(inst) = &mut moved
      && inst.fields.is_borrowed()
    {
      let len = inst.fields.len();
      let owned = self.take_field_storage(len);
      for (to, from) in owned.iter().zip(inst.fields.iter()) {
        to.set(from.get());
      }
      inst.fields = owned;
    }
    let bytes = Self::approx_size(&moved);
    let aged = gcbox.remembered.get();
    if aged {
      self.survivors_kept += 1;
    }
    let new_gcbox = if !self.keeps_survivors() || aged {
      self.promoted_count += 1;
      self.promoted_bytes += bytes;
      self.promote_into_old(moved)
    } else {
      self.survivor_count += 1;
      self.survivor_bytes += bytes;
      self.copy_to_survivors(moved)
    };
    gcbox.marked.set(true);
    gcbox.list_next.set(new_gcbox);
    worklist.push(unsafe { &(*new_gcbox).obj });
    unsafe { &(*new_gcbox).obj }
  }

  /// Copies a first-time survivor's payload into the survivor space for
  /// the cycle about to start. The copy is stamped with that cycle's
  /// epoch rather than this one's, so for the rest of this collection
  /// `forward_or_promote` leaves pointers to it alone, exactly as it
  /// does pointers into the old generation, and it is marked as having
  /// survived once. Returns the new box's address.
  fn copy_to_survivors(&mut self, obj: Obj) -> *const GcBox {
    let finalize = Self::needs_finalizer(&obj);
    let full = self
      .survivor_next
      .last()
      .is_none_or(|c| c.slots.len() == c.slots.capacity());
    if full {
      let chunk = self.survivor_spare.pop().unwrap_or_else(NurseryChunk::new);
      self.survivor_next.push(chunk);
    }
    let chunk = self.survivor_next.last_mut().unwrap();
    // Never beyond capacity (checked above), so the buffer never moves
    // and the address taken below stays good.
    chunk.slots.push(GcBox {
      live: Cell::new(true),
      marked: Cell::new(false),
      obj,
      generation: Cell::new(Generation::Young),
      remembered: Cell::new(true),
      list_next: Cell::new(std::ptr::null()),
      chunk_idx: Self::next_epoch(self.young_epoch),
    });
    let gcbox: *const GcBox = chunk.slots.last().unwrap();
    if finalize {
      self.survivor_finalize.push(gcbox);
    }
    gcbox
  }

  /// Shared cleanup for one dead `Obj` found during `reset_nursery`'s
  /// scan. `FieldStorage`'s backing allocation is recycled into `pool`
  /// instead of freed (see `field_storage_pool`'s own docs); every
  /// other `Obj` variant is dropped exactly as `drop_in_place` used to
  /// drop it.
  ///
  /// Free-standing (takes `pool` explicitly rather than `&mut self`)
  /// so `reset_nursery` can call it from inside a loop that's already
  /// borrowing a DIFFERENT field of `self` (`nursery_chunks`); the
  /// same disjoint-field-borrow pattern `VM::forward_slot` uses, and
  /// for the identical reason (see that function's own docs): a
  /// `&mut self` method here would make the borrow checker treat it as
  /// touching all of `self`, conflicting with the loop's own borrow
  /// even though the two never actually overlap.
  fn reclaim_dead_obj(pool: &mut FieldStoragePool, obj: Obj, pool_budget: usize) {
    match obj {
      Obj::Instance(instance) => {
        let (ptr, len) = instance.fields.into_raw_parts();
        if !ptr.is_null() {
          for i in 0..len {
            unsafe { (*ptr.add(i)).set(Value::nil()) };
          }
          if !pool.give(ptr, len, pool_budget) {
            drop(unsafe { FieldStorage::from_raw_parts(ptr, len) });
          }
        }
      },
      other => drop(other),
    }
  }

  /// How many bytes of recycled field storage this heap will hold on
  /// to: see `FIELD_STORAGE_POOL_BUDGET_FACTOR`.
  #[inline]
  fn field_storage_pool_budget(&self) -> usize {
    self.young_budget * FIELD_STORAGE_POOL_BUDGET_FACTOR
  }

  /// Reclaims the nursery after a minor collection's copy phase has
  /// fully drained its worklist. By then every young object still
  /// reachable has been forwarded, into the old generation or, the first
  /// time it survives, into the survivor space, so the rest is garbage,
  /// and none of it is visited: advancing `young_epoch`
  /// turns every box of this cycle into one `forward_or_promote` and
  /// `mark_object` treat as dead, the field arena is simply rewound,
  /// and the only objects that need individual attention are the ones
  /// on the finalization list, whose payload owns memory elsewhere.
  /// Of those, a forwarded one (`marked`) already had its payload moved
  /// out, and an unforwarded one has it dropped here, its instance
  /// field buffer, if any, going back to the pool.
  ///
  /// Every nursery chunk's length drops to zero without running any
  /// destructor, and up to `retained_nursery_chunks` of them stay
  /// allocated for the next cycle to bump-allocate into. Unlike the old
  /// generation's `sweep`, which returns an empty chunk's memory because
  /// an idle old chunk tends to stay idle, the nursery refills on every
  /// cycle, so a chunk emptied now is almost certainly wanted again
  /// within the next budget's worth of bytes. Only chunks beyond that,
  /// left over from an unusually large burst or a budget that has since
  /// shrunk, are freed.
  ///
  /// The survivor space rotates: the survivors this collection copied
  /// become the young generation's starting population, and the chunks
  /// that held the last cycle's survivors, every one of them now either
  /// promoted or dead, go back to the spare pool, or to the nursery when
  /// the pool already holds as many as the next collection is likely to
  /// need.
  ///
  /// Accounting follows the same shape: the old generation's figures
  /// plus what this cycle promoted, the new survivors counted as young
  /// from the start, and everything else allocated since the last reset
  /// gone.
  pub(crate) fn reset_nursery(&mut self) {
    let young_objects = self.young_objects();
    let pool_budget = self.field_storage_pool_budget();
    let finalize_len = self.finalize_len();
    let entries = self.finalize_buf.as_ptr();
    for i in 0..finalize_len {
      // SAFETY: every entry was written by `register_finalizer` (or its
      // inline twin in compiled code) this cycle and names a box in a
      // nursery chunk that is still allocated.
      let gcbox = unsafe { *entries.add(i) } as *mut GcBox;
      unsafe {
        if !(*gcbox).marked.get() {
          // A list whose elements are still inline owns nothing outside
          // its slot, so there is nothing to release.
          if let Obj::List(items) = &(*gcbox).obj
            && !(*items.as_ptr()).owns_buffer()
          {
            continue;
          }
          // Never forwarded, so `obj` still owns its payload; this is
          // its one and only move.
          let obj = std::ptr::read(&(*gcbox).obj);
          Self::reclaim_dead_obj(&mut self.field_storage_pool, obj, pool_budget);
        }
      }
    }
    if !self.finalize_cur.is_null() {
      self.finalize_cur = self.finalize_buf.as_mut_ptr();
    }
    let carried = std::mem::take(&mut self.survivor_finalize);
    for &gcbox in &carried {
      self.register_finalizer(gcbox);
    }
    self.survivor_finalize = carried;
    self.survivor_finalize.clear();

    let spent = std::mem::take(&mut self.survivor_chunks);
    for mut chunk in spent {
      // SAFETY: as for eden below: every survivor here was promoted
      // (moved out), dropped above, or owns nothing.
      unsafe { chunk.slots.set_len(0) };
      self.survivor_spare.push(chunk);
    }
    // The next collection's survivors most likely fill about as many
    // chunks as this one's, so that many spares stay. The rest join the
    // nursery, which takes chunks of the same size: a young generation
    // that has stopped keeping survivors, or has just grown, fills them
    // instead of asking the allocator for fresh ones while these sit
    // freed but still resident.
    let keep = self.survivor_next.len().min(self.survivor_spare.len());
    let released = self.survivor_spare.split_off(keep);
    self.survivor_chunks = std::mem::take(&mut self.survivor_next);

    for chunk in self.nursery_chunks.iter_mut() {
      // SAFETY: every payload in this chunk has been moved out, dropped
      // above, or owns nothing, so no destructor needs to run.
      unsafe { chunk.slots.set_len(0) };
    }
    self.nursery_chunks.extend(released);
    self.nursery_chunks.truncate(self.retained_nursery_chunks());
    self.nursery_fill_idx = 0;
    // Both null so the next `alloc`'s `cur == end` check routes
    // straight to `refill_nursery`, which re-derives them against
    // whichever chunks survived the truncate above. Leaving stale
    // pointers here would bump into a freed chunk's buffer.
    self.nursery_cur = std::ptr::null_mut();
    self.nursery_end = std::ptr::null_mut();

    self
      .field_arena_chunks
      .truncate(self.retained_field_arena_chunks());
    self.field_arena_idx = 0;
    self.field_arena_cur = std::ptr::null_mut();
    self.field_arena_end = std::ptr::null_mut();

    self.advance_epoch();

    self.old_bytes += self.promoted_bytes;
    self.old_live_count += self.promoted_count;
    self.young_carried = self.survivor_count;
    let now = std::time::Instant::now();
    if !self.promote_all {
      self.resize_young(young_objects, now.duration_since(self.cycle_start));
    }
    self.cycle_start = now;
    self.young_bytes_allocated = self.young_offset + self.survivor_bytes;
    self.decide_aging();
    if self.first_cycle && !self.promote_all {
      self.judged_survivors = 0;
      self.first_cycle = false;
    }
    self.promoted_bytes = 0;
    self.promoted_count = 0;
    self.survivor_bytes = 0;
    self.survivor_count = 0;
  }

  /// Chooses whether the next collection keeps first-time survivors
  /// young, from what became of the ones this collection judged. Aging
  /// stays on while fewer than half of them were still reachable, and
  /// goes off otherwise.
  ///
  /// With it off there is nothing to judge, so after a gap it comes back
  /// on for one cycle to take a fresh reading. Every try costs a program
  /// that keeps its survivors an extra copy of them, so the gap doubles
  /// each time a try says no, up to `AGING_PROBE_MAX`, and returns to
  /// `AGING_PROBE_MIN` once aging pays again.
  fn decide_aging(&mut self) {
    if self.judged_survivors > 0 {
      self.aging = self.survivors_kept * 2 < self.judged_survivors;
      if self.aging {
        self.aging_probe_interval = AGING_PROBE_MIN;
      } else if self.aging_probe {
        self.aging_probe_interval = (self.aging_probe_interval * 2).min(AGING_PROBE_MAX);
      }
      self.aging_probe = false;
      self.cycles_without_aging = 0;
    } else if !self.aging {
      self.cycles_without_aging += 1;
      if self.cycles_without_aging >= self.aging_probe_interval {
        self.aging = true;
        self.aging_probe = true;
        self.cycles_without_aging = 0;
      }
    }
    self.judged_survivors = self.survivor_count;
    self.survivors_kept = 0;
  }

  /// Sets the next cycle's young budget from the one just collected,
  /// which held `young_objects` and took `fill_time` to fill.
  ///
  /// Collecting less than `YOUNG_HOLD_COLLECTED` of the cycle means the
  /// program's young objects are outliving the budget, and the less was
  /// collected, the further the budget grows, up to the ceiling. A grown
  /// budget is rounded up to a power of two, for the same reasons the
  /// ceiling is rounded (see `nursery_ceiling`).
  /// Otherwise it holds, unless the cycle filled slowly enough to shrink
  /// (see `YOUNG_SLOW_FILL`).
  ///
  /// What survived is counted in objects rather than bytes, because the
  /// cost of a survivor is copying its slot. A string or a buffer keeps
  /// its contents where they are when it is promoted, so a program whose
  /// survivors are a few large buffers has almost nothing to copy, and a
  /// byte count would grow its budget for no gain.
  fn resize_young(&mut self, young_objects: usize, fill_time: std::time::Duration) {
    if young_objects == 0 {
      return;
    }
    let survived = (self.promoted_count + self.survivor_count) as f64 / young_objects as f64;
    let collected = (1.0 - survived).max(0.0);
    if collected < Self::YOUNG_HOLD_COLLECTED {
      let grown = if collected > 0.0 {
        self.young_budget as f64 * (Self::YOUNG_HOLD_COLLECTED / collected)
      } else {
        self.young_ceiling as f64
      };
      let grown = (grown as usize)
        .checked_next_power_of_two()
        .unwrap_or(usize::MAX);
      self.young_budget = grown.clamp(self.young_budget, self.young_ceiling);
    } else if fill_time >= Self::YOUNG_SLOW_FILL {
      self.young_budget = (self.young_budget / 2).max(self.young_floor);
    }
    self.young_offset = self.young_ceiling - self.young_budget;
  }

  /// How many emptied nursery chunks `reset_nursery` keeps for the next
  /// cycle to bump-allocate into: enough for the current budget, with
  /// one to spare for a burst that runs past it before the next
  /// safepoint. Keeping them saves a round trip through the allocator
  /// for every chunk of every cycle. Past the budget they are freed, so
  /// a budget that shrinks gives its memory back.
  fn retained_nursery_chunks(&self) -> usize {
    self.young_budget / YOUNG_CHUNK_BYTES + 1
  }

  /// How many field arena chunks to keep between cycles: enough for a
  /// budget's worth of instances made of nothing but fields, which no
  /// real cycle exceeds.
  fn retained_field_arena_chunks(&self) -> usize {
    let chunk_bytes = FIELD_ARENA_CHUNK_CELLS * std::mem::size_of::<Cell<Value>>();
    self.young_budget / chunk_bytes + 1
  }

  /// Lets go of what the young generation keeps between cycles, for a
  /// collection that gives memory back to the system: an explicit
  /// `zuri.reflect.gc()`, or one a waiting thread makes. The budget
  /// falls back to its floor and the chunks kept for a larger one are
  /// freed, where an ordinary collection keeps them because the next
  /// cycle is about to fill them again. The next burst of allocation
  /// grows the budget back as `resize_young` sees fit.
  ///
  /// Only right after a full collection, which leaves the young
  /// generation empty.
  pub(crate) fn shed_young(&mut self) {
    debug_assert_eq!(self.young_bytes(), 0);
    debug_assert!(self.survivor_chunks.is_empty());

    self.young_budget = self.young_floor;
    self.young_offset = self.young_ceiling - self.young_budget;
    self.young_bytes_allocated = self.young_offset;
    self.nursery_chunks.truncate(self.retained_nursery_chunks());
    self.survivor_spare.clear();
    self
      .field_arena_chunks
      .truncate(self.retained_field_arena_chunks());
    self.update_jit_gc_needed();
  }

  /// Starts a new nursery cycle, retiring every young box of the last
  /// except the survivors, which were stamped with the new epoch as they
  /// were copied.
  ///
  /// The epoch is a `u32`, so after four billion cycles it comes back
  /// round, and a box from the cycle that first used a number would
  /// read as alive again. Before any number is reused, every eden slot
  /// and every survivor slot not holding one of the new survivors has
  /// its epoch cleared to 0, which no cycle uses.
  fn advance_epoch(&mut self) {
    let wrapped = self.young_epoch == u32::MAX;
    self.young_epoch = Self::next_epoch(self.young_epoch);
    if wrapped {
      let chunks = self
        .nursery_chunks
        .iter_mut()
        .chain(self.survivor_spare.iter_mut())
        .map(|c| (c, 0))
        .chain(self.survivor_chunks.iter_mut().map(|c| {
          let live = c.slots.len();
          (c, live)
        }));
      for (chunk, first) in chunks {
        let base = chunk.slots.as_mut_ptr();
        for i in first..chunk.slots.capacity() {
          // SAFETY: in bounds of the chunk's buffer. The slot may never
          // have been written, so only this one field is written and
          // nothing is read.
          unsafe { std::ptr::addr_of_mut!((*base.add(i)).chunk_idx).write(0) };
        }
      }
    }
    self.young_header = Self::young_header_for(self.young_epoch);
  }

  pub fn alloc_string(&mut self, s: impl Into<String>) -> Value {
    self.alloc(Obj::string(s.into()))
  }

  /// `a + b` for two strings.
  ///
  /// Two flat strings are copied into a new one, as any single
  /// concatenation has to be, and the result is flagged `STR_CONCAT`.
  /// Appending to one of those, or to a rope, builds a rope instead: the
  /// new piece goes into a shared tail buffer rather than a fresh copy
  /// of everything before it, so a string built by `+=` in a loop costs
  /// time in proportion to its length rather than its square. The text
  /// is assembled once, when something first reads it.
  ///
  /// Both values must be strings.
  pub fn concat_strings(&mut self, a: Value, b: Value) -> Value {
    let Obj::Str(b_str) = (unsafe { &*b.as_obj() }) else {
      unreachable!("concat_strings() called with a non-string");
    };
    let b_text = b_str.text();
    if b_text.is_empty() {
      return a;
    }
    let Obj::Str(a_str) = (unsafe { &*a.as_obj() }) else {
      unreachable!("concat_strings() called with a non-string");
    };

    let total = a_str.byte_len() + b_text.len();
    let form = a_str.form().get();
    if total > u32::MAX as usize || (form != STR_ROPE && form != STR_CONCAT) {
      let a_text = a_str.text();
      if a_text.is_empty() {
        return b;
      }
      let mut joined = String::with_capacity(total);
      joined.push_str(a_text);
      joined.push_str(b_text);
      return self.alloc(Obj::Str(ObjStr::flat(joined, STR_CONCAT)));
    }

    let b_chars = b_str.char_len() as u32;
    let rope = match a_str.rope_parts() {
      Some(prior) if prior.owns_tail_end() => {
        unsafe { (*prior.tail.0.get()).push_str(b_text) };
        Rope {
          head: prior.head,
          tail: Rc::clone(&prior.tail),
          tail_len: prior.tail_len + b_text.len() as u32,
          len: total as u32,
          chars: prior.chars + b_chars,
        }
      },
      _ => Rope {
        head: a,
        tail: RopeTail::holding(b_text),
        tail_len: b_text.len() as u32,
        len: total as u32,
        chars: a_str.char_len() as u32 + b_chars,
      },
    };

    // The rope object itself is small, but the bytes it adds to a tail
    // and the buffer it will be assembled into are real memory, so they
    // count towards the next collection too.
    let added = b_text.len() * 2;
    self.young_bytes_allocated += added;
    self.alloc(Obj::Str(ObjStr::rope(rope)))
  }

  /// Deliberately `alloc_old`, not `alloc`; for `Compiler`'s own
  /// use building a chunk's CONSTANT POOL (method/field/class names,
  /// string literals, ...) specifically, never for runtime string
  /// creation. See `alloc_old`'s own docs: `jit::codegen::bake_const`
  /// bakes a constant's raw bits as a machine-code immediate, so
  /// anything that can end up in `Chunk::constants` needs the exact
  /// same "never moves" guarantee `ObjFunction` needs, for the exact
  /// same reason; and gains nothing from the nursery either way,
  /// since a constant pool entry lives exactly as long as its chunk.
  /// Allocates a COMPILE-TIME string constant, interned: two identical
  /// literals anywhere in the program (or across separately compiled
  /// modules) become one shared heap object.
  ///
  /// This is the funnel every constant-pool string goes through --
  /// literals, method names, field names, class names; so a name like
  /// `x` used at fifty sites costs one allocation instead of fifty, and
  /// the constant pool's total footprint becomes the program's set of
  /// DISTINCT strings rather than its count of string occurrences.
  ///
  /// Deliberately NOT extended to runtime-created strings. Interning
  /// pays only when strings repeat; for the string-BUILDING pattern
  /// (`b += c` in a loop) every intermediate is unique and short-lived,
  /// so hashing each one to find no match would be pure cost, and the
  /// table would grow without bound.
  ///
  /// Sharing is unobservable through the language's own semantics --
  /// strings are immutable and equality is by content, with no identity
  /// operator. The one place it shows is `natives::id`, which exposes
  /// raw addresses: `id` of two equal literals now matches. That was
  /// never a guarantee to break, since a string's address already
  /// changes when a minor collection promotes it.
  pub fn alloc_string_old(&mut self, s: impl Into<String>) -> Value {
    let s = s.into();
    if let Some(&existing) = self.interned_strings.get(s.as_str()) {
      return existing;
    }
    let key: Box<str> = s.as_str().into();
    let value = self.alloc_old(Obj::string(s));
    self.interned_strings.insert(key, value);
    value
  }

  /// `alloc_string_old` for borrowed text: the shared string when it is
  /// already interned, without building a `String` to look it up.
  ///
  /// For names a native hands out from a fixed vocabulary of its own,
  /// such as the kinds and field names of a syntax tree. Text a program
  /// supplies has no bound and belongs in `alloc_string`.
  pub fn intern_str(&mut self, text: &str) -> Value {
    match self.interned_strings.get(text) {
      Some(&existing) => existing,
      None => self.alloc_string_old(text),
    }
  }

  /// Every interned compile-time string, for the major collector's root
  /// scan: see `alloc_string_old`. Without this the sweep would free
  /// strings the table still points at.
  pub(crate) fn interned_strings(&self) -> impl Iterator<Item = Value> + '_ {
    self.interned_strings.values().copied()
  }

  pub fn alloc_bytes(&mut self, b: impl Into<Vec<u8>>) -> Value {
    self.alloc(Obj::Bytes(RefCell::new(b.into())))
  }

  pub fn alloc_bigint(&mut self, s: impl Into<BigInt>) -> Value {
    self.alloc(Obj::BigInt(s.into()))
  }

  /// `alloc_bigint`'s `alloc_old` counterpart: see
  /// `alloc_string_old`'s own docs; a `BigInt` literal can ALSO end
  /// up baked as a constant-pool immediate the same way a string
  /// literal can.
  pub fn alloc_bigint_old(&mut self, s: impl Into<BigInt>) -> Value {
    self.alloc_old(Obj::BigInt(s.into()))
  }

  pub fn alloc_list(&mut self, list: impl Into<ListStorage>) -> Value {
    self.alloc(Obj::List(RefCell::new(list.into())))
  }

  /// Builds a Dict from raw (key, value) pairs, de-duplicating by
  /// VALUE equality (not pointer identity; two distinct string
  /// objects with the same text collide, matching every other
  /// language's dict-literal semantics), keeping the LAST occurrence
  /// of any repeated key.
  pub fn alloc_dict(&mut self, pairs: Vec<(Value, Value)>) -> Value {
    let storage = DictStorage::from_pairs(pairs);
    self.alloc(Obj::Dict(RefCell::new(storage)))
  }

  /// Deliberately `alloc_old`, not `alloc`: see `alloc_old`'s own
  /// docs on why a function prototype must never be young.
  pub fn alloc_function(&mut self, mut f: ObjFunction) -> Value {
    f.chunk.shrink();
    self.alloc_old(Obj::Func(Box::new(f)))
  }

  /// Allocates a class METHOD's closure straight into the old
  /// generation, and every other closure into the nursery as usual.
  ///
  /// Same argument as `alloc_class`, one level down. A method closure
  /// is created once, by the `Instr::Closure`/`Instr::SetMethod` pair
  /// that runs when its class is declared, and then lives in that
  /// class's method table for as long as the class does; so the
  /// nursery never buys it anything, while its address moving out from
  /// under a compile-time-baked guard costs real performance silently
  /// (see `alloc_class`'s own docs for how that failure mode looks).
  ///
  /// Concretely, this is what makes `jit::CallTarget::ConstructKnown`
  /// able to bake a constructor's `Value` bits at all: with the
  /// closure immovable, `zuri_jit_construct_prepare` needs neither the
  /// `ObjClass` read that finds `constructor` nor the
  /// `ensure_stable_for_compiled_entry` generation probe; two
  /// dependent, cache-missing loads on every single instance built.
  ///
  /// Ordinary closures stay young deliberately: those genuinely are
  /// short-lived (a callback built inside a loop is the common case),
  /// which is exactly what the nursery is for.
  pub fn alloc_closure(&mut self, c: ObjClosure) -> Value {
    if c.function.as_func().owning_class_name.is_some() {
      return self.alloc_old(Obj::Closure(c));
    }
    self.alloc(Obj::Closure(c))
  }

  /// A closure in the old generation whatever it is, for one known to be
  /// called from compiled code before it could die young.
  pub fn alloc_closure_old(&mut self, c: ObjClosure) -> Value {
    self.alloc_old(Obj::Closure(c))
  }

  pub fn alloc_upvalue(&mut self, state: UpvalueState) -> Value {
    self.alloc(Obj::Upvalue(Cell::new(state)))
  }

  pub fn alloc_bound_method(&mut self, receiver: Value, method: Value) -> Value {
    self.alloc(Obj::BoundMethod(ObjBoundMethod { receiver, method }))
  }

  /// Convenience for a function that captures nothing (the common case:
  /// every top-level function, and any nested function that happens not
  /// to reference an enclosing local); allocates the prototype and
  /// wraps it in a trivial empty-upvalue closure in one step.
  pub fn alloc_plain_closure(&mut self, f: ObjFunction) -> Value {
    let proto_val = self.alloc_function(f);
    self.alloc_closure(ObjClosure {
      function: proto_val,
      upvalues: SmallVec::new(),
    })
  }

  /// Ordinary young allocation, deliberately NOT `alloc_old`.
  ///
  /// Moving natives to the old generation looks harmless; they're
  /// registered once at startup and live for the whole program; but
  /// `alloc_old` runs a `write_barrier`, joining every native to the
  /// remembered set immediately. `sweep` frees old boxes (and drops
  /// whole chunks) without unlinking them from that intrusive list
  /// threaded through `GcBox::list_next`, and `promote_into_old` can
  /// then recycle such a slot and truncate the chain; a real
  /// use-after-free, not a theoretical one.
  ///
  /// `jit::codegen` therefore may NOT bake a native's address as a
  /// call-site guard, since a young native relocates on its first minor
  /// collection; it guards on the `NativeFn` pointer instead, which
  /// relocation cannot change. See `obj_native_func_offset`.
  pub fn alloc_native(&mut self, native: NativeFunction) -> Value {
    self.alloc(Obj::Native(native))
  }

  /// Deliberately `alloc_old`, not `alloc`; the same decision, for
  /// the same reason, as `alloc_function` right above.
  ///
  /// A class is a declaration-time entity: one is created per `class`
  /// statement, never in a loop, and it stays reachable from every
  /// instance's own `class` field for as long as any instance lives.
  /// Born in the nursery it would survive every minor collection
  /// anyway, so the only thing the young generation ever did for it
  /// was copy it once; and then RELOCATE it, which is the part that
  /// actively broke things.
  ///
  /// Relocation is what makes this load-bearing rather than a micro-
  /// optimization. `jit::CallTarget` and `jit::CompileFacts
  /// ::self_class_bits` bake a class's `Value` bits into generated
  /// code as a compile-time guard immediate. A function crosses its
  /// warmup threshold long before the first minor collection has had
  /// any reason to run, so those bits were routinely taken while the
  /// class was still young; and the moment it was promoted, every
  /// guard baked against it stopped matching FOREVER. The optimization
  /// did not misbehave, it silently stopped existing, permanently
  /// falling back to the general path with no signal that anything was
  /// wrong. Allocating old makes the address stable for the process's
  /// lifetime, which is what those guards always assumed.
  ///
  /// Safe with respect to the generational invariant because every
  /// mutation that stores a `Value` into a class; `SetFieldInit`,
  /// `SetMethod`, `DeclareStatic`, `FinalizeClass`, in both the
  /// interpreter and `jit::runtime`; already ends in a
  /// `write_barrier` on the class, so old-to-young references out of
  /// one are tracked by the remembered set exactly as they must be.
  /// (`DeclareField` needs none: it stores only a name and a `u16`
  /// slot index, never a `Value`.)
  pub fn alloc_class(&mut self, class: ObjClass) -> Value {
    let value = self.alloc_old(Obj::Class(Box::new(RefCell::new(class))));
    value.as_class().fill_display(value.to_bits());
    value
  }

  pub fn alloc_instance(&mut self, class: Value, field_count: usize) -> Value {
    let fields = self.young_field_storage(field_count);
    {
      let class = class.as_class();
      if !class.runs_initializers {
        for &(slot, value) in &class.defaults {
          fields[slot as usize].set(value);
        }
      }
    }
    let size = SLOT_BYTES + fields_outside_slot(field_count);
    self.alloc_sized(Obj::Instance(ObjInstance { class, fields }), size)
  }

  /// Pops a recycled buffer of exactly `len` cells off
  /// `field_storage_pool` if one's available, otherwise falls back to a
  /// real allocation: see `field_storage_pool`'s own docs. Every
  /// pooled buffer was reset to all-`Value::nil()` before being pushed
  /// (`reset_nursery`), so this upholds `FieldStorage::new`'s exact
  /// postcondition either way.
  fn take_field_storage(&mut self, len: usize) -> FieldStorage {
    if len <= INLINE_FIELDS {
      return FieldStorage::new(len);
    }
    if let Some(ptr) = self.field_storage_pool.take(len) {
      return unsafe { FieldStorage::from_raw_parts(ptr, len) };
    }
    FieldStorage::new(len)
  }

  pub fn alloc_range(&mut self, lower: f64, upper: f64) -> Value {
    self.alloc(Obj::Range {
      lower,
      upper,
      step: Cell::new(1.0),
    })
  }

  pub fn alloc_file(&mut self, fh: FileHandle) -> Value {
    self.alloc(Obj::File(Box::new(RefCell::new(fh))))
  }

  pub fn alloc_module(&mut self, m: ObjModule) -> Value {
    self.alloc(Obj::Module(Box::new(RefCell::new(m))))
  }

  pub fn alloc_module_binding(&mut self, b: ObjModuleBinding) -> Value {
    self.alloc(Obj::ModuleBinding(Box::new(b)))
  }

  pub fn alloc_ptr<T: 'static + Send>(&mut self, type_name: &'static str, value: T) -> Value {
    self.alloc(Obj::Ptr(RefCell::new(ObjPtr {
      type_name,
      value: Box::new(value),
    })))
  }

  /// Like `alloc_ptr`, for a payload that's already been through
  /// `ObjPtr::take` on some OTHER heap (possibly on another thread --
  /// that's the entire point) and is now just a type-erased box with
  /// no concrete `T` left to name. Used only by
  /// `modules::isolate_util::transfer`, rebuilding a moved `Ptr` on
  /// a destination isolate.
  pub fn alloc_ptr_boxed(&mut self, type_name: &'static str, value: Box<dyn Any + Send>) -> Value {
    self.alloc(Obj::Ptr(RefCell::new(ObjPtr { type_name, value })))
  }

  /// Drop every object whose address isn't in `reachable`, then
  /// recompute `old_bytes` and re-arm `next_gc` off the resulting
  /// live size. Returns how many objects were freed.
  ///
  /// This only performs the sweep half of mark-and-sweep; `reachable`
  /// must already be the complete, transitively-closed set of live
  /// objects (see `VM::collect_garbage`), or anything missing from it
  /// gets freed out from under whatever still references it.
  ///
  /// Visits every resident chunk. A slot that's live but wasn't marked
  /// this cycle is garbage: its contents are dropped in place and it
  /// goes on its chunk's local free list. A chunk whose live_count hits
  /// zero; every slot in it dead; is dropped ENTIRELY, returning its
  /// backing allocation (and, for a block this size, typically the
  /// underlying pages) to the allocator instead of holding it as
  /// permanent inventory.
  ///
  /// This is a full (major) sweep. `VM::collect_garbage` always flushes
  /// the nursery first (via `VM::collect_minor`), so every live slot
  /// found here is definitionally `Old`.
  pub fn sweep(&mut self) -> usize {
    let pool_budget = self.field_storage_pool_budget();
    let mut freed = 0;

    for idx in 0..self.chunks.len() {
      let live_count_after;
      let became_reusable;

      {
        let Some(chunk) = self.chunks[idx].as_mut() else {
          continue;
        };
        let had_capacity = !chunk.free.is_empty() || chunk.slots.len() < chunk.slots.capacity();

        for gcbox in chunk.slots.iter_mut() {
          if !gcbox.live.get() {
            continue;
          }
          if gcbox.marked.get() {
            gcbox.marked.set(false);
          } else {
            self.old_bytes = self.old_bytes.saturating_sub(Self::approx_size(&gcbox.obj));
            // Route through the same FieldStorage-recycling path
            // `reset_nursery` uses instead of a plain assignment-drop:
            // most of a binary-tree-shaped workload's garbage survives
            // long enough to be promoted (see `reclaim_dead_obj`'s own
            // docs), so THIS is where the majority of its FieldStorage
            // actually dies; skipping the pool here left it fed
            // almost exclusively by the rare object that dies still in
            // the nursery.
            let obj = std::mem::replace(
              &mut gcbox.obj,
              Obj::Range {
                lower: 0.0,
                upper: 0.0,
                step: Cell::new(1.0),
              },
            );
            Self::reclaim_dead_obj(&mut self.field_storage_pool, obj, pool_budget);
            gcbox.live.set(false);
            chunk.live_count -= 1;
            chunk.free.push(gcbox as *mut GcBox);
            freed += 1;
          }
        }

        live_count_after = chunk.live_count;
        became_reusable = !had_capacity && !chunk.free.is_empty();
      }

      if live_count_after == 0 {
        self.chunks[idx] = None; // whole chunk reclaimed here
      } else if became_reusable {
        self.candidates.push(idx);
      }
    }

    self.old_live_count -= freed;
    self.live_after_collection = self.bytes_allocated();
    // Re-armed against the surviving OLD set specifically; the same
    // quantity `needs_major_gc` now tests, so `GC_HEAP_GROW_FACTOR`
    // means what it says: allow the long-lived set to grow by half
    // again before paying for another full collection.
    self.next_gc = ((self.old_bytes_allocated() as f32 * Self::GC_HEAP_GROW_FACTOR) as usize)
      .max(Self::MIN_NEXT_GC);
    freed
  }

  /// Drains the remembered set, clearing each entry's `remembered`
  /// flag (so a future write to the same object properly re-queues
  /// it) and returning the objects that were in it, for a minor
  /// collection to walk as extra mark roots. A major collection also
  /// calls this, discarding the result, purely to reset the flags --
  /// a full scan makes every existing entry redundant, and leaving the
  /// flags set without the list behind them would silently stop a
  /// future write from ever re-queuing that object.
  pub(crate) fn drain_remembered(&self) -> Vec<*const Obj> {
    let mut out = Vec::new();
    REMEMBERED_HEAD.with(|head| {
      let mut ptr = head.replace(std::ptr::null());
      while !ptr.is_null() {
        let gcbox = unsafe { &*ptr };
        gcbox.remembered.set(false);
        out.push(&gcbox.obj as *const Obj);
        ptr = gcbox.list_next.get();
      }
    });
    out
  }
}

#[cfg(test)]
mod field_storage_tests {
  use super::*;

  /// `jit::codegen`'s eventual fast path needs these offsets to be
  /// exactly what `#[repr(C)]` promises; verify it directly rather
  /// than trusting the derivation.
  #[test]
  fn offsets_match_repr_c_expectations() {
    assert_eq!(std::mem::offset_of!(FieldStorage, ptr), 0);
    assert_eq!(std::mem::offset_of!(FieldStorage, len), 8);
    assert_eq!(std::mem::offset_of!(FieldStorage, inline), 16);
  }

  #[test]
  fn read_write_roundtrip_heap() {
    let mut fs = FieldStorage::new(4);
    assert_eq!(fs.len(), 4);
    for c in fs.iter() {
      assert!(c.get().is_nil());
    }
    fs[0].set(Value::number(42.0));
    fs[3].set(Value::number(7.0));
    assert_eq!(fs[0].get().as_number(), 42.0);
    assert!(fs[1].get().is_nil());
    assert!(fs[2].get().is_nil());
    assert_eq!(fs[3].get().as_number(), 7.0);

    let mut count = 0;
    for c in fs.iter_mut() {
      *c.get_mut() = Value::number(count as f64);
      count += 1;
    }
    assert_eq!(fs[2].get().as_number(), 2.0);
  }

  #[test]
  fn read_write_roundtrip_inline() {
    let fs = FieldStorage::new(2);
    assert_eq!(fs.len(), 2);
    for c in fs.iter() {
      assert!(c.get().is_nil());
    }
    fs[0].set(Value::number(10.0));
    fs[1].set(Value::number(20.0));
    assert_eq!(fs[0].get().as_number(), 10.0);
    assert_eq!(fs[1].get().as_number(), 20.0);
  }

  #[test]
  fn zero_length_is_safe() {
    let fs = FieldStorage::new(0);
    assert_eq!(fs.len(), 0);
    assert!(fs.iter().next().is_none());
  }

  /// Repeated alloc/drop in a loop is the closest a unit test gets to
  /// proving the `Drop` impl neither leaks nor double-frees without
  /// reaching for a whole separate tool; ASAN/valgrind is the real
  /// verification, run separately, but this at least exercises the
  /// exact `Box::into_raw`/`Box::from_raw` round trip many times over
  /// varied sizes.
  #[test]
  fn many_alloc_drop_cycles() {
    for n in 0..200 {
      let fs = FieldStorage::new(n % 17);
      drop(fs);
    }
  }
}

#[cfg(test)]
mod young_shedding_tests {
  use super::*;

  /// A budget that has grown keeps the chunks it used through an
  /// ordinary collection, since the next cycle is about to fill them;
  /// a collection that gives memory back keeps only the floor's.
  #[test]
  fn shedding_keeps_only_the_floors_chunks() {
    let mut heap = Heap::with_young_ceiling(64 * 1024 * 1024);
    heap.young_budget = heap.young_ceiling;
    heap.young_offset = 0;
    heap.young_bytes_allocated = 0;

    // Ranges own nothing outside their slot, so the reset below can
    // retire every one of them without a collection behind it.
    let chunks = heap.young_floor / YOUNG_CHUNK_BYTES + 4;
    for _ in 0..chunks * YOUNG_CHUNK_SLOTS {
      heap.alloc_range(0.0, 1.0);
    }
    heap.promote_all = true;
    heap.reset_nursery();
    let kept = heap.nursery_chunks.len();

    heap.shed_young();

    assert!(kept >= chunks);
    assert_eq!(heap.young_budget, heap.young_floor);
    assert_eq!(
      heap.nursery_chunks.len(),
      heap.young_floor / YOUNG_CHUNK_BYTES + 1
    );
    assert_eq!(heap.young_bytes(), 0);
  }
}

#[cfg(test)]
mod young_count_tests {
  use super::*;

  /// Every young object fills one nursery slot, so the count follows the
  /// cursor through a chunk and into the next, and a reset that keeps
  /// nothing young leaves only the old generation counted.
  #[test]
  fn counts_follow_the_nursery() {
    let mut heap = Heap::with_young_ceiling(64 * 1024 * 1024);
    heap.alloc_old(Obj::Range {
      lower: 0.0,
      upper: 1.0,
      step: Cell::new(1.0),
    });
    let old_bytes = heap.bytes_allocated();
    assert_eq!(heap.object_count(), 1);

    let made = YOUNG_CHUNK_SLOTS + 10;
    for i in 0..made {
      heap.alloc_range(0.0, 1.0);
      assert_eq!(heap.object_count(), i + 2);
    }
    assert!(heap.nursery_fill_idx > 0);
    assert_eq!(heap.bytes_allocated(), old_bytes + heap.young_bytes());
    assert_eq!(heap.old_bytes_allocated(), old_bytes);

    heap.promote_all = true;
    heap.reset_nursery();
    assert_eq!(heap.object_count(), 1);
    assert_eq!(heap.bytes_allocated(), old_bytes);
  }
}
