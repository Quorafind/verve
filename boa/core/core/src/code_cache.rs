//! A module's or a script's compiled code, written down and read back: Boa's half of a code
//! cache.
//!
//! [`Module::code_cache`](crate::Module::code_cache) compiles a module with every function it
//! declares and writes down what linking it needs: its import and export entries, its scopes
//! and its code. [`Module::from_code_cache`](crate::Module::from_code_cache) reads that back
//! into a module that links and runs as the parsed one would, without parsing or compiling.
//! It checks every code block at once but makes only the module's own: a function's code block
//! is made from its bytes when the function is first called, as a lazily compiled function's is
//! compiled then.
//!
//! [`Script::code_cache`](crate::Script::code_cache) and
//! [`Script::from_code_cache`](crate::Script::from_code_cache) do the same for classic scripts,
//! including scripts with top-level `var`, `function`, and global lexical (`let`/`const`/`class`)
//! declarations (except non-strict scripts with Annex B.3.2.2 block-level function declarations).
//!
//! [`Module::from_code_cache_authenticated`](crate::Module::from_code_cache_authenticated) and
//! [`Script::from_code_cache_authenticated`](crate::Script::from_code_cache_authenticated) take
//! ownership of bytes that the embedder has already authenticated (for example, by HMAC-SHA256)
//! without copying them. They check the header, section bounds, metadata, and top-level code
//! block at load time, and defer decoding and full bytecode/table verification of each nested
//! function (and its scopes/strings) until that function is first called.
//!
//! # What is checked, and what is trusted
//!
//! Reading checks that the bytes are well formed, so that bytes that were damaged or written by
//! another build are refused rather than run:
//!
//! - the header: this format, this build's [`fingerprint`], the length and digest of the source
//!   text the code was compiled from, and the global scope it was compiled against;
//! - every length, count, index, section offset and tag, against what is left to read and what
//!   it indexes;
//! - every scope: binding flags, names bound once, binding indices within the scope, and acyclic
//!   outer references;
//! - every code block: its flags; its bytecode, instruction by instruction, with each register
//!   within the frame and each jump to the start of an instruction; its exception handlers; its
//!   constants and source map; every span within the source text;
//! - every binding of the global scope it names, against the realm it is read into.
//!
//! Nothing read is trusted to be in bounds, and reading never panics. Well-formed code is run as
//! written, though: what its instructions do with constant, binding and inline cache indices is
//! not proved here, and code written by someone else can do whatever bytecode can. So the bytes
//! must come from a writer the embedder trusts, as it trusts the source text itself; an embedder
//! that keeps them on disk must authenticate them (Verve signs them with a key of its own).

use std::{
    cell::{Cell, RefCell},
    ops::Deref,
    path::Path,
    rc::Rc,
    sync::Arc,
};

use boa_ast::{
    LinearPosition, LinearSpan, Position, Span,
    declaration::{
        ImportAttribute as AstImportAttribute, ImportEntry, ImportName, IndirectExportEntry,
        LocalExportEntry, ReExportImportName,
    },
    expression::Identifier,
    scope::{BindingLocator, BindingParts, Scope, ScopeParts},
};
use boa_interner::{Interner, Sym};
use rustc_hash::{FxHashMap, FxHashSet};
use thin_vec::ThinVec;

use crate::{
    JsBigInt, JsString, SpannedSourceText,
    builtins::function::ThisMode,
    bytecompiler::ToJsString,
    heap::HeapBox,
    module::{CompiledModule, ImportAttribute, ModuleCode, ModuleRequest},
    realm::Realm,
    spanned_source_text::SourceText,
    string::JsStrVariant,
    vm::{
        ArrayLiteralElement, ArrayLiteralSite, CodeBlock, CodeBlockFlags, Constant,
        GlobalFunctionBinding, Handler, LazyCode, ObjectLiteralSite,
        opcode::{Address, Bytecode, Opcode, Operand},
        source_info::{SourceInfo, SourceMap, SourcePath},
    },
};

const MAGIC: [u8; 4] = *b"BOAC";
/// The layout of what is written down; changed whenever it changes.
const FORMAT: u32 = 9;
/// More registers than a frame of real code has, so a count beyond it is refused.
const MAX_REGISTERS: u32 = 1 << 20;

/// What code written down by this build can be read by: this format, Boa's version, this build's
/// opcodes and the features that change what code compiles to. Code written by a build with
/// another fingerprint is refused; an embedder can mix the fingerprint into its own key for a
/// cache entry, with what identifies its own build.
#[must_use]
pub fn fingerprint() -> u64 {
    let mut hash = Fnv::new();
    hash.write(&FORMAT.to_le_bytes());
    hash.write(env!("CARGO_PKG_VERSION").as_bytes());
    for opcode in 0..=u8::MAX {
        hash.write(Opcode::decode(opcode).as_str().as_bytes());
        hash.write(&[0]);
    }
    hash.write(&[u8::from(cfg!(feature = "annex-b"))]);
    hash.write(&(size_of::<CodeBlock>() as u64).to_le_bytes());
    hash.finish()
}

/// Whether every module parsed is written down and read back before it is used: the
/// `BOA_CODE_CACHE_ROUNDTRIP` test switch (`1` to turn it on), read once.
pub(crate) fn round_trip() -> bool {
    static ROUND_TRIP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ROUND_TRIP.get_or_init(|| {
        std::env::var("BOA_CODE_CACHE_ROUNDTRIP").is_ok_and(|value| {
            matches!(
                cow_utils::CowUtils::cow_to_ascii_lowercase(value.trim()).as_ref(),
                "1" | "true" | "on" | "yes"
            )
        })
    })
}

/// FNV-1a: a digest to tell apart, not to authenticate.
struct Fnv(u64);

impl Fnv {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn write_u16s(&mut self, units: &[u16]) {
        for unit in units {
            self.write(&unit.to_le_bytes());
        }
    }

    const fn finish(&self) -> u64 {
        self.0
    }
}

/// The digest of the global scope's bindings: code is compiled against them (a name bound
/// there is found by its index, any other on the global object), so it must be read into a
/// realm whose global scope binds the same names.
fn global_digest(global: &Scope) -> u64 {
    global_digest_excluding(global, &(0..0))
}

/// Like [`global_digest`], ignoring any binding whose position falls in `exclude` (a script's own
/// global lexical declarations, so writing a cache after evaluation produces the same pre-run
/// digest as writing before evaluation).
fn global_digest_excluding(global: &Scope, exclude: &std::ops::Range<u32>) -> u64 {
    let parts = global.parts();
    let mut hash = Fnv::new();
    hash.write(&parts.index.to_le_bytes());
    // The bindings code can find: not those of a script parsed but not run, nor those excluded.
    let visible = parts
        .bindings
        .iter()
        .enumerate()
        .filter(|(pos, binding)| {
            !exclude.contains(&(*pos as u32))
                && global
                    .get_binding(&binding.name)
                    .is_some_and(|found| found.binding_index() == binding.index)
        })
        .map(|(_, binding)| binding);
    for binding in visible {
        write_digest_string(&mut hash, &binding.name);
        hash.write(&binding.index.to_le_bytes());
        hash.write(&[binding.semantic_flags()]);
    }
    hash.finish()
}

/// A digest of the global scope of `context`'s realm, as it is now: the bindings code compiled
/// now finds by index. Code written down against one digest is only read back against the
/// same; an embedder can mix it into its own key for a cache entry, so realms whose global
/// scopes differ keep entries of their own.
#[must_use]
pub fn global_scope_fingerprint(context: &crate::Context) -> u64 {
    global_digest(context.realm().scope())
}

fn write_digest_string(hash: &mut Fnv, string: &JsString) {
    match string.as_str().variant() {
        JsStrVariant::Latin1(bytes) => {
            hash.write(&[0]);
            hash.write(&(bytes.len() as u64).to_le_bytes());
            hash.write(bytes);
        }
        JsStrVariant::Utf16(units) => {
            hash.write(&[1]);
            hash.write(&(units.len() as u64).to_le_bytes());
            hash.write_u16s(units);
        }
    }
}

#[inline]
const fn zigzag_decode(value: u64) -> i64 {
    ((value >> 1) as i64) ^ (-((value & 1) as i64))
}

#[inline]
fn write_u8(out: &mut Vec<u8>, value: u8) {
    out.push(value);
}

#[inline]
fn write_u32(out: &mut Vec<u8>, value: u32) {
    write_u64(out, u64::from(value));
}

#[inline]
fn write_u64(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

#[inline]
fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    write_u64(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

#[inline]
fn write_position(out: &mut Vec<u8>, position: Position) {
    write_u32(out, position.line_number());
    write_u32(out, position.column_number());
}

fn write_section(out: &mut Vec<u8>, offsets: &[u32], payload: &[u8]) -> Option<()> {
    let count = u32::try_from(offsets.len().checked_sub(1)?).ok()?;
    let total = u32::try_from(payload.len()).ok()?;
    debug_assert_eq!(offsets.first().copied(), Some(0));
    debug_assert_eq!(offsets.last().copied(), Some(total));
    write_u32(out, count);
    out.reserve(offsets.len() * 4 + payload.len());
    for &offset in offsets {
        out.extend_from_slice(&offset.to_le_bytes());
    }
    out.extend_from_slice(payload);
    Some(())
}

// ---- Writing ----

/// What written-down code is: a module's, with what links it, or a script's, which links
/// nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Module,
    Script,
}

/// Writes down a compiled module, or answers `None` if something in it cannot be: a function
/// not compiled yet, code shared between two places, or a scope outside the realm's.
pub(crate) fn write_module(
    code: &ModuleCode,
    compiled: &CompiledModule,
    source_text: &SourceText,
    realm: &Realm,
    interner: &Interner,
    heap: &mut boa_heap::Heap,
) -> Option<Vec<u8>> {
    let mut writer = Writer::new(realm, interner, heap);
    writer.collect_code(&compiled.codeblock)?;
    let root = writer.scope_ref(&compiled.scope)?;
    writer.collect_scopes()?;

    let mut meta = Vec::new();
    writer.write_module_code(&mut meta, code);
    write_u32(&mut meta, root);
    writer.write_functions(&mut meta, &compiled.functions);

    let (scope_offsets, scope_payload) = writer.build_scopes()?;
    let (code_offsets, code_payload) = writer.build_codes()?;

    writer.finish(
        source_text,
        Kind::Module,
        &(0..0),
        &meta,
        (&scope_offsets, &scope_payload),
        (&code_offsets, &code_payload),
    )
}

/// Writes down a compiled classic script, including its top-level `var`, `function`, and global
/// lexical (`let`/`const`/`class`) declarations, or answers `None` if something in it cannot be
/// written down (a function not compiled yet, a scope outside the realm's, or inconsistent global
/// lexical binding indices).
pub(crate) fn write_script(
    codeblock: &HeapBox<CodeBlock>,
    source_text: &SourceText,
    realm: &Realm,
    interner: &Interner,
    global_lexicals: &std::ops::Range<u32>,
    heap: &mut boa_heap::Heap,
) -> Option<Vec<u8>> {
    let parts = realm.scope().parts();
    let start = global_lexicals.start as usize;
    let end = global_lexicals.end as usize;
    if start > end || end > parts.bindings.len() {
        return None;
    }
    let lexicals = &parts.bindings[start..end];
    for (offset, binding) in lexicals.iter().enumerate() {
        if binding.index != global_lexicals.start + offset as u32 {
            return None;
        }
    }

    let mut writer = Writer::new(realm, interner, heap);
    let mut meta = Vec::new();
    write_u32(&mut meta, lexicals.len() as u32);
    if !lexicals.is_empty() {
        write_u32(&mut meta, global_lexicals.start);
        for binding in lexicals {
            let name_id = writer.intern_string(&binding.name);
            write_u32(&mut meta, name_id);
            write_u32(&mut meta, binding.index);
            write_u8(&mut meta, binding.flags);
        }
    }
    writer.collect_code(codeblock)?;
    writer.collect_scopes()?;

    let (scope_offsets, scope_payload) = writer.build_scopes()?;
    let (code_offsets, code_payload) = writer.build_codes()?;

    writer.finish(
        source_text,
        Kind::Script,
        global_lexicals,
        &meta,
        (&scope_offsets, &scope_payload),
        (&code_offsets, &code_payload),
    )
}

struct Writer<'a> {
    interner: &'a Interner,
    heap: &'a mut boa_heap::Heap,
    global: Scope,
    string_ids: FxHashMap<JsString, u32>,
    strings: Vec<JsString>,
    scope_ids: FxHashMap<usize, u32>,
    scopes: Vec<Scope>,
    code_ids: FxHashMap<usize, u32>,
    codes: Vec<HeapBox<CodeBlock>>,
}

impl<'a> Writer<'a> {
    fn new(realm: &Realm, interner: &'a Interner, heap: &'a mut boa_heap::Heap) -> Self {
        Self {
            interner,
            heap,
            global: realm.scope().clone(),
            string_ids: FxHashMap::default(),
            strings: Vec::new(),
            scope_ids: FxHashMap::default(),
            scopes: Vec::new(),
            code_ids: FxHashMap::default(),
            codes: Vec::new(),
        }
    }

    fn intern_string(&mut self, string: &JsString) -> u32 {
        if let Some(&id) = self.string_ids.get(string) {
            return id;
        }
        let id = self.strings.len() as u32;
        self.strings.push(string.clone());
        self.string_ids.insert(string.clone(), id);
        id
    }

    fn write_string_ref(&mut self, out: &mut Vec<u8>, string: &JsString) {
        let id = self.intern_string(string);
        write_u32(out, id);
    }

    fn write_sym_ref(&mut self, out: &mut Vec<u8>, sym: Sym) {
        let string = sym.to_js_string(self.interner);
        self.write_string_ref(out, &string);
    }

    fn write_attributes(&mut self, out: &mut Vec<u8>, attributes: &[AstImportAttribute]) {
        write_u32(out, attributes.len() as u32);
        for attribute in attributes {
            self.write_sym_ref(out, attribute.key());
            self.write_sym_ref(out, attribute.value());
        }
    }

    fn write_request(&mut self, out: &mut Vec<u8>, request: &ModuleRequest) {
        self.write_string_ref(out, request.specifier());
        write_u32(out, request.attributes().len() as u32);
        for attribute in request.attributes() {
            self.write_string_ref(out, attribute.key());
            self.write_string_ref(out, attribute.value());
        }
    }

    fn write_locator(&mut self, out: &mut Vec<u8>, locator: &BindingLocator) {
        let (name, scope, index, unique) = locator.parts();
        self.write_string_ref(out, &name);
        write_u32(out, scope);
        write_u32(out, index);
        write_u32(out, unique);
    }

    fn write_module_code(&mut self, out: &mut Vec<u8>, code: &ModuleCode) {
        write_u8(out, u8::from(code.has_tla));
        write_u32(out, code.requested_modules.len() as u32);
        for request in &code.requested_modules {
            self.write_request(out, request);
        }
        write_u32(out, code.import_entries.len() as u32);
        for entry in &code.import_entries {
            self.write_sym_ref(out, entry.module_request());
            match entry.import_name() {
                ImportName::Namespace => write_u8(out, 0),
                ImportName::Name(name) => {
                    write_u8(out, 1);
                    self.write_sym_ref(out, name);
                }
            }
            let local = entry.local_name();
            self.write_sym_ref(out, local.sym());
            write_position(out, boa_ast::Spanned::span(&local).start());
            write_position(out, boa_ast::Spanned::span(&local).end());
            self.write_attributes(out, entry.attributes());
        }
        write_u32(out, code.local_export_entries.len() as u32);
        for entry in &code.local_export_entries {
            self.write_sym_ref(out, entry.local_name());
            self.write_sym_ref(out, entry.export_name());
        }
        write_u32(out, code.indirect_export_entries.len() as u32);
        for entry in &code.indirect_export_entries {
            self.write_sym_ref(out, entry.module_request());
            match entry.import_name() {
                ReExportImportName::Star => write_u8(out, 0),
                ReExportImportName::Name(name) => {
                    write_u8(out, 1);
                    self.write_sym_ref(out, name);
                }
            }
            self.write_sym_ref(out, entry.export_name());
            self.write_attributes(out, entry.attributes());
        }
        write_u32(out, code.star_export_entries.len() as u32);
        for request in &code.star_export_entries {
            self.write_request(out, request);
        }
    }

    fn write_functions(&mut self, out: &mut Vec<u8>, functions: &[(u32, BindingLocator)]) {
        write_u32(out, functions.len() as u32);
        for (index, locator) in functions {
            write_u32(out, *index);
            self.write_locator(out, locator);
        }
    }

    /// Numbers a code block and those nested in it, parents first.
    fn collect_code(&mut self, code: &HeapBox<CodeBlock>) -> Option<()> {
        let code = &CodeBlock::read_back(code, self.heap)?;
        let address = std::ptr::from_ref::<CodeBlock>(code) as usize;
        if self.code_ids.contains_key(&address) {
            return None;
        }
        self.code_ids.insert(address, self.codes.len() as u32);
        self.codes.push(code.clone());
        for constant in &code.constants {
            if let Constant::Function(function) = constant {
                self.collect_code(function)?;
            }
        }
        Some(())
    }

    /// The number a scope is written down as: 0 for the realm's global scope, `n` for the
    /// `n`th of the module's, its outer scopes numbered first.
    fn scope_ref(&mut self, scope: &Scope) -> Option<u32> {
        if scope.ptr_eq(&self.global) {
            return Some(0);
        }
        if let Some(id) = self.scope_ids.get(&scope.addr()) {
            return Some(*id);
        }
        self.scope_ref(scope.outer()?)?;
        self.scopes.push(scope.clone());
        let id = self.scopes.len() as u32;
        self.scope_ids.insert(scope.addr(), id);
        Some(id)
    }

    /// Numbers the scopes code blocks find as constants: those other than their own and the
    /// scopes outside them.
    fn collect_scopes(&mut self) -> Option<()> {
        for index in 0..self.codes.len() {
            let code = self.codes[index].clone();
            for constant in &code.constants {
                if let Constant::Scope(scope) = constant {
                    self.scope_ref(scope)?;
                }
            }
        }
        Some(())
    }

    fn build_strings(&self) -> Option<(Vec<u32>, Vec<u8>)> {
        let mut offsets = Vec::with_capacity(self.strings.len() + 1);
        let mut payload = Vec::with_capacity(self.strings.len() * 12);
        offsets.push(0);
        for string in &self.strings {
            match string.as_str().variant() {
                JsStrVariant::Latin1(bytes) => {
                    payload.push(0);
                    payload.extend_from_slice(bytes);
                }
                JsStrVariant::Utf16(units) => {
                    payload.push(1);
                    payload.reserve(units.len() * 2);
                    for unit in units {
                        payload.extend_from_slice(&unit.to_le_bytes());
                    }
                }
            }
            offsets.push(u32::try_from(payload.len()).ok()?);
        }
        Some((offsets, payload))
    }

    fn build_scopes(&mut self) -> Option<(Vec<u32>, Vec<u8>)> {
        let mut offsets = Vec::with_capacity(self.scopes.len() + 1);
        let mut payload = Vec::with_capacity(self.scopes.len() * 24);
        offsets.push(0);
        for index in 0..self.scopes.len() {
            let scope = self.scopes[index].clone();
            let outer = match scope.outer() {
                None => 0,
                Some(outer) if outer.ptr_eq(&self.global) => 0,
                Some(outer) => *self.scope_ids.get(&outer.addr())?,
            };
            write_u32(&mut payload, outer);
            let parts = scope.parts();
            write_u32(&mut payload, parts.index);
            write_u8(
                &mut payload,
                u8::from(parts.function)
                    | (u8::from(parts.arrow) << 1)
                    | (u8::from(parts.this_escaped) << 2),
            );
            write_u32(&mut payload, parts.bindings.len() as u32);
            for binding in &parts.bindings {
                self.write_string_ref(&mut payload, &binding.name);
                write_u32(&mut payload, binding.index);
                write_u8(&mut payload, binding.flags);
            }
            offsets.push(u32::try_from(payload.len()).ok()?);
        }
        Some((offsets, payload))
    }

    fn build_codes(&mut self) -> Option<(Vec<u32>, Vec<u8>)> {
        let mut offsets = Vec::with_capacity(self.codes.len() + 1);
        let mut payload = Vec::with_capacity(self.codes.len() * 64);
        offsets.push(0);
        for index in 0..self.codes.len() {
            let code = self.codes[index].clone();
            self.write_code(&mut payload, &code)?;
            offsets.push(u32::try_from(payload.len()).ok()?);
        }
        Some((offsets, payload))
    }

    fn write_code(&mut self, out: &mut Vec<u8>, code: &CodeBlock) -> Option<()> {
        // Stub header first so `CachedModule::stub` only reads the leading bytes.
        write_u32(
            out,
            u32::from(
                code.flags
                    .get()
                    .difference(CodeBlockFlags::TRANSIENT_RUNTIME)
                    .bits(),
            ),
        );
        write_u32(out, code.length);
        write_u32(out, code.parameter_length);
        write_u8(
            out,
            match code.this_mode {
                ThisMode::Lexical => 0,
                ThisMode::Strict => 1,
                ThisMode::Global => 2,
            },
        );
        self.write_string_ref(out, code.name());
        match code.source_info.text_spanned().span() {
            None => write_u8(out, 0),
            Some(span) => {
                write_u8(out, 1);
                write_u64(out, span.start().pos() as u64);
                write_u64(out, span.end().pos() as u64);
            }
        }
        write_u32(out, u32::from(code.expected_properties));

        // Code body.
        write_u32(out, code.register_count);
        write_u32(out, code.mapped_arguments_binding_indices.len() as u32);
        for index in &code.mapped_arguments_binding_indices {
            write_u32(out, index.map_or(0, |index| index + 1));
        }
        write_bytes(out, &code.bytecode.bytes);
        write_u32(out, code.constants.len() as u32);
        for constant in &code.constants {
            match constant {
                Constant::String(string) => {
                    write_u8(out, 0);
                    self.write_string_ref(out, string);
                }
                Constant::Function(function) => {
                    write_u8(out, 1);
                    let function = CodeBlock::read_back(function, self.heap)?;
                    let address = std::ptr::from_ref::<CodeBlock>(&*function) as usize;
                    let id = *self.code_ids.get(&address)?;
                    write_u32(out, id);
                }
                Constant::BigInt(bigint) => {
                    write_u8(out, 2);
                    write_bytes(out, bigint.to_string_radix(16).as_bytes());
                }
                Constant::Scope(scope) => {
                    write_u8(out, 3);
                    let id = self.scope_ref(scope)?;
                    write_u32(out, id);
                }
            }
        }
        write_u32(out, code.bindings.len() as u32);
        for locator in &code.bindings {
            self.write_locator(out, locator);
        }
        write_u32(out, code.handlers.len() as u32);
        for handler in &code.handlers {
            write_u32(out, handler.start.as_u32());
            write_u32(out, handler.end.as_u32());
            write_u32(out, handler.environment_count);
        }
        write_u32(out, code.ic.len() as u32);
        for ic_name in &code.ic {
            self.write_string_ref(out, ic_name);
        }
        write_u32(out, code.object_literals.len() as u32);
        for s in &code.object_literals {
            write_u32(out, s.keys.len() as u32);
            s.keys.iter().for_each(|k| self.write_string_ref(out, k));
        }
        write_u32(out, code.array_literals.len() as u32);
        for s in &code.array_literals {
            write_u32(out, s.elements.len() as u32);
            for e in &s.elements {
                match e {
                    ArrayLiteralElement::Hole => write_u8(out, 0),
                    ArrayLiteralElement::Int32(i) => {
                        write_u8(out, 1);
                        write_u32(out, i.cast_unsigned());
                    }
                    ArrayLiteralElement::Float64(f) => {
                        write_u8(out, 2);
                        write_u64(out, f.to_bits());
                    }
                    ArrayLiteralElement::Bool(b) => {
                        write_u8(out, 3);
                        write_u8(out, u8::from(*b));
                    }
                    ArrayLiteralElement::Null => write_u8(out, 4),
                    ArrayLiteralElement::Undefined => write_u8(out, 5),
                    ArrayLiteralElement::String(st) => {
                        write_u8(out, 6);
                        self.write_string_ref(out, st);
                    }
                }
            }
        }

        // Delta + zigzag encoded source map (stored natively in wire format on `SourceMap`).
        let map = code.source_info.map();
        write_u32(out, map.entry_count());
        out.extend_from_slice(map.encoded_bytes());

        write_u32(out, code.global_lexs.len() as u32);
        for index in &code.global_lexs {
            write_u32(out, *index);
        }
        write_u32(out, code.global_fns.len() as u32);
        for binding in &code.global_fns {
            write_u32(out, binding.name_index);
            write_u32(out, binding.function_index);
        }
        write_u32(out, code.global_vars.len() as u32);
        for index in &code.global_vars {
            write_u32(out, *index);
        }
        let fb_slots = code.feedback_metadata.slots();
        write_u32(out, fb_slots.len() as u32);
        for &kind in fb_slots {
            out.push(kind as u8);
        }
        Some(())
    }

    fn finish(
        &self,
        source_text: &SourceText,
        kind: Kind,
        exclude_global: &std::ops::Range<u32>,
        meta: &[u8],
        scopes: (&[u32], &[u8]),
        codes: (&[u32], &[u8]),
    ) -> Option<Vec<u8>> {
        let (string_offsets, string_payload) = self.build_strings()?;
        let (source_len, source_digest) = source_text.len_and_digest();
        let total = 64
            + string_offsets.len() * 4
            + string_payload.len()
            + meta.len()
            + scopes.0.len() * 4
            + scopes.1.len()
            + codes.0.len() * 4
            + codes.1.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&MAGIC);
        write_u32(&mut out, FORMAT);
        write_u64(&mut out, fingerprint());
        write_u64(&mut out, source_len as u64);
        write_u64(&mut out, source_digest);
        write_u64(
            &mut out,
            global_digest_excluding(&self.global, exclude_global),
        );
        write_u8(&mut out, u8::from(kind == Kind::Script));

        write_section(&mut out, &string_offsets, &string_payload)?;
        out.extend_from_slice(meta);
        write_section(&mut out, scopes.0, scopes.1)?;
        write_section(&mut out, codes.0, codes.1)?;
        Some(out)
    }
}

// ---- Reading ----

/// Why written-down code was refused.
pub(crate) type Refused = &'static str;

type Read<T> = Result<T, Refused>;

/// Read-only backing bytes for an authenticated code-cache entry.
///
/// Allows embedders to pass either owned heap bytes (`Vec<u8>`) or a zero-copy slice of a shared
/// immutable backing such as a memory-mapped pack file.
pub struct CodeCacheBuffer {
    inner: CodeCacheBufferInner,
}

enum CodeCacheBufferInner {
    Owned(Box<[u8]>),
    Shared {
        backing: Arc<dyn AsRef<[u8]> + Send + Sync>,
        range: std::ops::Range<usize>,
    },
}

impl CodeCacheBuffer {
    /// Creates a buffer referencing `range` inside a shared immutable `backing`.
    ///
    /// Returns `None` if `range` is out of bounds or inverted.
    #[must_use]
    pub fn from_shared(
        backing: Arc<dyn AsRef<[u8]> + Send + Sync>,
        range: std::ops::Range<usize>,
    ) -> Option<Self> {
        let len = (*backing).as_ref().len();
        if range.start > range.end || range.end > len {
            return None;
        }
        Some(Self {
            inner: CodeCacheBufferInner::Shared { backing, range },
        })
    }

    /// Returns the buffer's bytes as a slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        match &self.inner {
            CodeCacheBufferInner::Owned(bytes) => bytes,
            CodeCacheBufferInner::Shared { backing, range } => {
                &(**backing).as_ref()[range.start..range.end]
            }
        }
    }
}

impl From<Vec<u8>> for CodeCacheBuffer {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            inner: CodeCacheBufferInner::Owned(bytes.into_boxed_slice()),
        }
    }
}

impl From<Box<[u8]>> for CodeCacheBuffer {
    fn from(bytes: Box<[u8]>) -> Self {
        Self {
            inner: CodeCacheBufferInner::Owned(bytes),
        }
    }
}

impl AsRef<[u8]> for CodeCacheBuffer {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Deref for CodeCacheBuffer {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl std::fmt::Debug for CodeCacheBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeCacheBuffer")
            .field("len", &self.as_slice().len())
            .finish_non_exhaustive()
    }
}

enum CacheBytes<'a> {
    Borrowed(&'a [u8]),
    Buffer(CodeCacheBuffer),
}

impl CacheBytes<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Buffer(buffer) => buffer.as_slice(),
        }
    }

    fn into_buffer(self) -> CodeCacheBuffer {
        match self {
            Self::Borrowed(bytes) => CodeCacheBuffer::from(bytes.to_vec()),
            Self::Buffer(buffer) => buffer,
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    fn u8(&mut self) -> Read<u8> {
        let byte = *self.bytes.get(self.pos).ok_or("truncated")?;
        self.pos += 1;
        Ok(byte)
    }

    fn u64(&mut self) -> Read<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            let bits = u64::from(byte & 0x7f);
            if shift == 63 && bits > 1 {
                return Err("varint overflows");
            }
            value |= bits << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err("varint too long")
    }

    fn u32(&mut self) -> Read<u32> {
        u32::try_from(self.u64()?).map_err(|_| "number out of range")
    }

    fn bool(&mut self) -> Read<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("not a boolean"),
        }
    }

    /// A count of things that take at least `size` bytes each, no more than are left.
    fn count(&mut self, size: usize) -> Read<usize> {
        let count = usize::try_from(self.u64()?).map_err(|_| "count out of range")?;
        if count
            .checked_mul(size)
            .is_none_or(|bytes| bytes > self.remaining())
        {
            return Err("count beyond the end");
        }
        Ok(count)
    }

    fn take(&mut self, len: usize) -> Read<&'a [u8]> {
        let end = self.pos.checked_add(len).ok_or("length out of range")?;
        let bytes = self.bytes.get(self.pos..end).ok_or("truncated")?;
        self.pos = end;
        Ok(bytes)
    }

    fn bytes(&mut self) -> Read<&'a [u8]> {
        let len = self.count(1)?;
        self.take(len)
    }

    fn position(&mut self) -> Read<Position> {
        let line = self.u32()?;
        let column = self.u32()?;
        if line == 0 || column == 0 {
            return Err("position at line or column 0");
        }
        Ok(Position::new(line, column))
    }
}

/// An indexed section `[count, offsets: [u32 LE; count + 1], payload]` inside a cache buffer.
#[derive(Clone, Copy)]
struct Section {
    count: usize,
    offsets_start: usize,
    payload_start: usize,
    payload_end: usize,
}

impl Section {
    fn read(reader: &mut Reader<'_>) -> Read<Self> {
        let count = usize::try_from(reader.u32()?).map_err(|_| "count out of range")?;
        let entries = count.checked_add(1).ok_or("count out of range")?;
        let offsets_len = entries.checked_mul(4).ok_or("offsets out of range")?;
        let offsets_start = reader.pos;
        let offsets_bytes = reader.take(offsets_len)?;
        let first = u32::from_le_bytes([
            offsets_bytes[0],
            offsets_bytes[1],
            offsets_bytes[2],
            offsets_bytes[3],
        ]);
        if first != 0 {
            return Err("section offsets do not start at 0");
        }
        let last_off = offsets_len - 4;
        let total_len = u32::from_le_bytes([
            offsets_bytes[last_off],
            offsets_bytes[last_off + 1],
            offsets_bytes[last_off + 2],
            offsets_bytes[last_off + 3],
        ]) as usize;
        let payload_start = reader.pos;
        let _ = reader.take(total_len)?;
        let payload_end = reader.pos;
        Ok(Self {
            count,
            offsets_start,
            payload_start,
            payload_end,
        })
    }

    #[inline]
    fn item<'b>(&self, bytes: &'b [u8], index: usize) -> Read<&'b [u8]> {
        if index >= self.count {
            return Err("section index out of range");
        }
        let off = self.offsets_start + index * 4;
        let start = u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
            as usize;
        let end = u32::from_le_bytes([
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ]) as usize;
        let payload_len = self.payload_end - self.payload_start;
        if start > end || end > payload_len {
            return Err("corrupt section offset");
        }
        Ok(&bytes[self.payload_start + start..self.payload_start + end])
    }

    fn verify_all_offsets(&self, bytes: &[u8]) -> Read<()> {
        let payload_len = self.payload_end - self.payload_start;
        let mut prev = 0usize;
        for index in 1..=self.count {
            let off = self.offsets_start + index * 4;
            let cur =
                u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
                    as usize;
            if cur < prev || cur > payload_len {
                return Err("non-monotonic section offsets");
            }
            prev = cur;
        }
        Ok(())
    }
}

fn decode_string_record(slice: &[u8]) -> Read<JsString> {
    let (&tag, data) = slice.split_first().ok_or("truncated string")?;
    match tag {
        0 => Ok(JsString::from(crate::string::JsStr::latin1(data))),
        1 => {
            if !data.len().is_multiple_of(2) {
                return Err("truncated utf16 string");
            }
            let units: Vec<u16> = data
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            Ok(JsString::from(&units[..]))
        }
        _ => Err("unknown string encoding"),
    }
}

fn verify_string_record(slice: &[u8]) -> Read<()> {
    let (&tag, data) = slice.split_first().ok_or("truncated string")?;
    match tag {
        0 => Ok(()),
        1 if data.len().is_multiple_of(2) => Ok(()),
        1 => Err("truncated utf16 string"),
        _ => Err("unknown string encoding"),
    }
}

/// On-demand string lookup backed by a [`Section`] before [`CachedModule`] is built.
struct StringTable<'a> {
    bytes: &'a [u8],
    section: Section,
}

impl StringTable<'_> {
    fn get(&self, id: u32) -> Read<JsString> {
        let slice = self.section.item(self.bytes, id as usize)?;
        decode_string_record(slice)
    }

    fn sym(&self, id: u32, interner: &mut Interner) -> Read<Sym> {
        let string = self.get(id)?;
        let units = string.to_vec();
        Ok(interner.get_or_intern(&units[..]))
    }

    fn verify_all(&self) -> Read<()> {
        self.section.verify_all_offsets(self.bytes)?;
        for index in 0..self.section.count {
            let slice = self.section.item(self.bytes, index)?;
            verify_string_record(slice)?;
        }
        Ok(())
    }
}

fn read_attributes(
    reader: &mut Reader<'_>,
    strings: &StringTable<'_>,
    interner: &mut Interner,
) -> Read<Box<[AstImportAttribute]>> {
    let count = reader.count(2)?;
    let mut attributes = Vec::with_capacity(count);
    for _ in 0..count {
        let key = strings.sym(reader.u32()?, interner)?;
        let value = strings.sym(reader.u32()?, interner)?;
        attributes.push(AstImportAttribute::new(key, value));
    }
    Ok(attributes.into_boxed_slice())
}

fn read_request(reader: &mut Reader<'_>, strings: &StringTable<'_>) -> Read<ModuleRequest> {
    let specifier = strings.get(reader.u32()?)?;
    let count = reader.count(2)?;
    let mut attributes = Vec::with_capacity(count);
    for _ in 0..count {
        let key = strings.get(reader.u32()?)?;
        let value = strings.get(reader.u32()?)?;
        attributes.push(ImportAttribute::new(key, value));
    }
    Ok(ModuleRequest::new(specifier, attributes.into_boxed_slice()))
}

fn read_locator(
    reader: &mut Reader<'_>,
    get_string: &dyn Fn(u32) -> Read<JsString>,
) -> Read<BindingLocator> {
    let name = get_string(reader.u32()?)?;
    let scope = reader.u32()?;
    let index = reader.u32()?;
    let unique = reader.u32()?;
    Ok(BindingLocator::from_parts(name, scope, index, unique))
}

fn read_module_code(
    reader: &mut Reader<'_>,
    strings: &StringTable<'_>,
    path: Option<&Path>,
    interner: &mut Interner,
) -> Read<ModuleCode> {
    let has_tla = reader.bool()?;
    let count = reader.count(2)?;
    let mut requested_modules = indexmap::IndexSet::default();
    for _ in 0..count {
        if !requested_modules.insert(read_request(reader, strings)?) {
            return Err("a module requested twice");
        }
    }
    let count = reader.count(4)?;
    let mut import_entries = Vec::with_capacity(count);
    for _ in 0..count {
        let module_request = strings.sym(reader.u32()?, interner)?;
        let import_name = match reader.u8()? {
            0 => ImportName::Namespace,
            1 => ImportName::Name(strings.sym(reader.u32()?, interner)?),
            _ => return Err("unknown import name"),
        };
        let local = strings.sym(reader.u32()?, interner)?;
        let start = reader.position()?;
        let end = reader.position()?;
        if start > end {
            return Err("span ends before it starts");
        }
        let attributes = read_attributes(reader, strings, interner)?;
        import_entries.push(ImportEntry::new(
            module_request,
            import_name,
            Identifier::new(local, Span::new(start, end)),
            attributes,
        ));
    }
    let count = reader.count(2)?;
    let mut local_export_entries = Vec::with_capacity(count);
    for _ in 0..count {
        let local = strings.sym(reader.u32()?, interner)?;
        let export = strings.sym(reader.u32()?, interner)?;
        local_export_entries.push(LocalExportEntry::new(local, export));
    }
    let count = reader.count(4)?;
    let mut indirect_export_entries = Vec::with_capacity(count);
    for _ in 0..count {
        let module_request = strings.sym(reader.u32()?, interner)?;
        let import_name = match reader.u8()? {
            0 => ReExportImportName::Star,
            1 => ReExportImportName::Name(strings.sym(reader.u32()?, interner)?),
            _ => return Err("unknown re-export name"),
        };
        let export_name = strings.sym(reader.u32()?, interner)?;
        let attributes = read_attributes(reader, strings, interner)?;
        indirect_export_entries.push(IndirectExportEntry::new(
            module_request,
            import_name,
            export_name,
            attributes,
        ));
    }
    let count = reader.count(2)?;
    let mut star_export_entries = Vec::with_capacity(count);
    for _ in 0..count {
        star_export_entries.push(read_request(reader, strings)?);
    }
    let requested = |module_request: Sym, attributes: &[AstImportAttribute]| {
        let request =
            ModuleRequest::from_ast(module_request.to_js_string(interner), attributes, interner);
        requested_modules.contains(&request)
    };
    if !import_entries
        .iter()
        .all(|entry| requested(entry.module_request(), entry.attributes()))
        || !indirect_export_entries
            .iter()
            .all(|entry| requested(entry.module_request(), entry.attributes()))
        || !star_export_entries
            .iter()
            .all(|request| requested_modules.contains(request))
    {
        return Err("an import or export of a module the module does not request");
    }
    Ok(ModuleCode {
        has_tla,
        requested_modules,
        path: path.map(Path::to_path_buf),
        import_entries,
        local_export_entries,
        indirect_export_entries,
        star_export_entries,
    })
}

fn read_scope_body(
    reader: &mut Reader<'_>,
    outer: Scope,
    get_string: &dyn Fn(u32) -> Read<JsString>,
) -> Read<Scope> {
    let index = reader.u32()?;
    let flags = reader.u8()?;
    if flags & !0b111 != 0 {
        return Err("unknown scope flags");
    }
    let count = reader.count(3)?;
    let mut bindings = Vec::with_capacity(count);
    for _ in 0..count {
        let name = get_string(reader.u32()?)?;
        let binding_index = reader.u32()?;
        let binding_flags = reader.u8()?;
        bindings.push(BindingParts {
            name,
            index: binding_index,
            flags: binding_flags,
        });
    }
    let parts = ScopeParts {
        index,
        function: flags & 1 != 0,
        arrow: flags & 2 != 0,
        this_escaped: flags & 4 != 0,
        bindings,
    };
    Scope::from_parts(outer, parts)
}

fn read_stub_header(
    reader: &mut Reader<'_>,
    source_len: usize,
    get_string: &dyn Fn(u32) -> Read<JsString>,
) -> Read<StubHeader> {
    let flags = u16::try_from(reader.u32()?).map_err(|_| "unknown code flags")?;
    let flags = CodeBlockFlags::from_bits(flags).ok_or("unknown code flags")?;
    let length = reader.u32()?;
    let parameter_length = reader.u32()?;
    let this_mode = match reader.u8()? {
        0 => ThisMode::Lexical,
        1 => ThisMode::Strict,
        2 => ThisMode::Global,
        _ => return Err("unknown this mode"),
    };
    let name = get_string(reader.u32()?)?;
    let span = if reader.bool()? {
        let start = usize::try_from(reader.u64()?).map_err(|_| "span out of range")?;
        let end = usize::try_from(reader.u64()?).map_err(|_| "span out of range")?;
        if start > end || end > source_len {
            return Err("a span outside the source text");
        }
        Some(LinearSpan::new(
            LinearPosition::new(start),
            LinearPosition::new(end),
        ))
    } else {
        None
    };
    let expected_properties =
        u16::try_from(reader.u32()?).map_err(|_| "expected_properties out of range")?;
    Ok(StubHeader {
        flags,
        length,
        parameter_length,
        this_mode,
        name,
        span,
        expected_properties,
    })
}

struct StubHeader {
    flags: CodeBlockFlags,
    length: u32,
    parameter_length: u32,
    this_mode: ThisMode,
    name: JsString,
    span: Option<LinearSpan>,
    expected_properties: u16,
}

/// A code block as read, before the code blocks it nests are made.
struct RawCode {
    stub: StubHeader,
    register_count: u32,
    mapped_arguments_binding_indices: ThinVec<Option<u32>>,
    bytecode: Box<[u8]>,
    constants: Vec<RawConstant>,
    bindings: Box<[BindingLocator]>,
    handlers: ThinVec<Handler>,
    ic: Box<[JsString]>,
    object_literals: Box<[ObjectLiteralSite]>,
    array_literals: Box<[ArrayLiteralSite]>,
    source_map_count: u32,
    source_map_encoded: Box<[u8]>,
    global_lexs: Box<[u32]>,
    global_fns: Box<[GlobalFunctionBinding]>,
    global_vars: Box<[u32]>,
    feedback_metadata: crate::vm::feedback::FeedbackMetadata,
}

enum RawConstant {
    String(JsString),
    Function(usize),
    BigInt(JsBigInt),
    Scope(Scope),
}

/// Code read back — a module's, or a script's: the bytes of its indexed sections, with strings,
/// scopes and code blocks decoded on demand when functions are first called (see `LazyCode`).
#[doc(hidden)]
#[allow(missing_docs)]
pub struct CachedModule {
    bytes: CodeCacheBuffer,
    strings_sec: Section,
    scopes_sec: Section,
    codes_sec: Section,
    strings: RefCell<FxHashMap<u32, JsString>>,
    scopes: RefCell<FxHashMap<u32, Scope>>,
    last_trim_epoch: Cell<u64>,
    global: Scope,
    /// Number of bindings in `global` right after this module/script was loaded
    /// (including `pending_lexicals`).
    global_bindings_at_load: u32,
    pending_lexicals: Box<[BindingParts]>,
    source_text: SourceText,
    source_len: usize,
    path: SourcePath,
    /// `true` when `from_code_cache` already verified every code block up front.
    verified_eagerly: bool,
}

impl std::fmt::Debug for CachedModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedModule")
            .field("bytes", &self.bytes.len())
            .field("codes", &self.codes_sec.count)
            .finish_non_exhaustive()
    }
}

impl CachedModule {
    /// Returns `(ptr, owned_heap_bytes, shared_mmap_bytes, cached_entries)` for telemetry.
    pub(crate) fn memory_info(&self) -> (usize, usize, usize, usize) {
        let ptr = std::ptr::from_ref(self).addr();
        let (owned, shared) = match &self.bytes.inner {
            CodeCacheBufferInner::Owned(b) => (b.len(), 0),
            CodeCacheBufferInner::Shared { range, .. } => (0, range.len()),
        };
        let entries = self.strings.try_borrow().map_or(0, |s| s.len())
            + self.scopes.try_borrow().map_or(0, |s| s.len());
        (ptr, owned, shared, entries)
    }

    /// Clears cached decoded `JsString` and `Scope` maps once per GC epoch and shrinks their
    /// backing tables back to zero so idle modules retain zero heap overhead beyond the mmap view.
    pub(crate) fn trim_caches(&self, epoch: u64) {
        if epoch != 0 && self.last_trim_epoch.get() == epoch {
            return;
        }
        self.last_trim_epoch.set(epoch);
        if let Ok(mut strings) = self.strings.try_borrow_mut() {
            strings.clear();
            strings.shrink_to_fit();
        }
        if let Ok(mut scopes) = self.scopes.try_borrow_mut() {
            scopes.clear();
            scopes.shrink_to_fit();
        }
    }

    fn string(&self, id: u32) -> Read<JsString> {
        let index = id as usize;
        if index >= self.strings_sec.count {
            return Err("no such string");
        }
        if let Some(string) = self.strings.borrow().get(&id) {
            return Ok(string.clone());
        }
        let slice = self.strings_sec.item(&self.bytes, index)?;
        let string = decode_string_record(slice)?;
        self.strings.borrow_mut().insert(id, string.clone());
        Ok(string)
    }

    fn scope(&self, id: u32) -> Read<Scope> {
        if id == 0 {
            return Ok(self.global.clone());
        }
        if (id as usize) > self.scopes_sec.count {
            return Err("no such scope");
        }
        if let Some(scope) = self.scopes.borrow().get(&id) {
            return Ok(scope.clone());
        }
        // Iteratively collect unmaterialized ancestors. Strict `outer_id < cur_id` guarantees acyclicity.
        let mut chain = Vec::new();
        let mut cur_id = id;
        while cur_id != 0 {
            if self.scopes.borrow().contains_key(&cur_id) {
                break;
            }
            let cur_idx = (cur_id - 1) as usize;
            let slice = self.scopes_sec.item(&self.bytes, cur_idx)?;
            let mut reader = Reader {
                bytes: slice,
                pos: 0,
            };
            let outer_id = reader.u32()?;
            if outer_id >= cur_id {
                return Err("scope inside one not read yet");
            }
            chain.push((cur_id, outer_id, slice, reader.pos));
            cur_id = outer_id;
        }
        for (cur_id, outer_id, slice, body_pos) in chain.into_iter().rev() {
            let outer = if outer_id == 0 {
                self.global.clone()
            } else {
                self.scopes
                    .borrow()
                    .get(&outer_id)
                    .cloned()
                    .ok_or("no such scope")?
            };
            let mut reader = Reader {
                bytes: slice,
                pos: body_pos,
            };
            let scope = read_scope_body(&mut reader, outer, &|sid| self.string(sid))?;
            if reader.remaining() != 0 {
                return Err("bytes after scope");
            }
            self.scopes.borrow_mut().insert(cur_id, scope);
        }
        self.scopes
            .borrow()
            .get(&id)
            .cloned()
            .ok_or("no such scope")
    }

    /// The stub of the code block `index`: what is read of a function before it runs, with its
    /// record to read when it is first called.
    fn stub(self: &Rc<Self>, index: usize) -> Read<CodeBlock> {
        let slice = self.codes_sec.item(&self.bytes, index)?;
        let mut reader = Reader {
            bytes: slice,
            pos: 0,
        };
        let meta = read_stub_header(&mut reader, self.source_len, &|sid| self.string(sid))?;
        let mut code = CodeBlock::new(meta.name.clone(), meta.length, false);
        code.flags.set(meta.flags);
        code.this_mode = meta.this_mode;
        code.parameter_length = meta.parameter_length;
        code.expected_properties = meta.expected_properties;
        code.source_info = SourceInfo::new(
            SourceMap::empty(self.path.clone()),
            meta.name,
            SpannedSourceText::new(self.source_text.clone(), meta.span),
        );
        code.lazy = Some(Box::new(LazyCode::cached(self.clone(), index)));
        Ok(code)
    }

    /// Makes the code block `index` from its record, with stubs for the code blocks it nests.
    /// In authenticated on-demand mode (`!self.verified_eagerly`), runs full bytecode, table,
    /// handler, source-map, and global-binding verification on this record before returning it.
    pub(crate) fn code(
        self: &Rc<Self>,
        index: usize,
        heap: &mut boa_heap::Heap,
    ) -> Read<CodeBlock> {
        let slice = self.codes_sec.item(&self.bytes, index)?;
        let mut reader = Reader {
            bytes: slice,
            pos: 0,
        };
        let ctx = ReadCodeCtx {
            index,
            code_count: self.codes_sec.count,
            scope_count: self.scopes_sec.count,
            source_len: self.source_len,
            verify: !self.verified_eagerly,
            global: &self.global,
            global_bindings_at_load: self.global_bindings_at_load,
            pending_lexicals: &self.pending_lexicals,
        };
        let raw = read_code(&mut reader, &ctx, &|sid| self.string(sid), &|id| {
            self.scope(id)
        })?;
        if reader.remaining() != 0 {
            return Err("bytes after code");
        }
        let mut constants = ThinVec::with_capacity(raw.constants.len());
        for constant in raw.constants {
            constants.push(match constant {
                RawConstant::String(string) => Constant::String(string),
                RawConstant::Function(child) => {
                    Constant::Function(HeapBox::new_in(self.stub(child)?, heap))
                }
                RawConstant::BigInt(bigint) => Constant::BigInt(bigint),
                RawConstant::Scope(scope) => Constant::Scope(scope),
            });
        }
        Ok(CodeBlock {
            flags: Cell::new(raw.stub.flags),
            length: raw.stub.length,
            parameter_length: raw.stub.parameter_length,
            register_count: raw.register_count,
            this_mode: raw.stub.this_mode,
            mapped_arguments_binding_indices: raw.mapped_arguments_binding_indices,
            bytecode: Bytecode {
                bytes: raw.bytecode,
            },
            constants,
            bindings: raw.bindings,
            handlers: raw.handlers,
            ic: raw.ic,
            expected_properties: raw.stub.expected_properties,
            object_literals: raw.object_literals,
            array_literals: raw.array_literals,
            source_info: SourceInfo::new(
                SourceMap::from_encoded(
                    raw.source_map_count,
                    raw.source_map_encoded,
                    self.path.clone(),
                ),
                raw.stub.name,
                SpannedSourceText::new(self.source_text.clone(), raw.stub.span),
            ),
            global_lexs: raw.global_lexs,
            global_fns: raw.global_fns,
            global_vars: raw.global_vars,
            debug_id: CodeBlock::get_next_codeblock_id(),
            #[cfg(feature = "trace")]
            traced: std::cell::Cell::new(false),
            lazy: None,
            sfi: crate::heap::HeapOptCell::none(),
            cached_stub: crate::heap::HeapOptCell::none(),
            feedback_metadata: raw.feedback_metadata,
            osr_rejected_pcs: Cell::new([0; 4]),
        })
    }
}

/// Reads the header [`Writer::finish`] wrote: what code is, this format's and this build's,
/// compiled from `source_text` against `realm`'s global scope.
///
/// When `verify_source_digest` is `false` (authenticated paths where the embedder already keyed
/// and MAC-verified the entry against the exact source text), skips recomputing the source digest
/// over the entire file and reads `source_len` from the authenticated header.
fn read_header(
    reader: &mut Reader<'_>,
    source_text: &SourceText,
    realm: &Realm,
    verify_source_digest: bool,
) -> Read<(Scope, Kind, usize)> {
    if reader.take(4)? != MAGIC {
        return Err("not written-down code");
    }
    if reader.u32()? != FORMAT {
        return Err("another format");
    }
    if reader.u64()? != fingerprint() {
        return Err("written by another build");
    }
    let source_len = if verify_source_digest {
        let (source_len, digest) = source_text.len_and_digest();
        if reader.u64()? != source_len as u64 || reader.u64()? != digest {
            return Err("compiled from another source text");
        }
        source_len
    } else {
        let source_len = usize::try_from(reader.u64()?).map_err(|_| "source too long")?;
        let _digest = reader.u64()?;
        source_len
    };
    let global = realm.scope().clone();
    if reader.u64()? != global_digest(&global) {
        return Err("compiled against another global scope");
    }
    let kind = match reader.u8()? {
        0 => Kind::Module,
        1 => Kind::Script,
        _ => return Err("unknown kind of code"),
    };
    Ok((global, kind, source_len))
}

fn verify_all_scopes(
    bytes: &[u8],
    scopes_sec: &Section,
    strings: &StringTable<'_>,
    global: &Scope,
) -> Read<Vec<Scope>> {
    scopes_sec.verify_all_offsets(bytes)?;
    let mut scopes = Vec::with_capacity(scopes_sec.count);
    for index in 0..scopes_sec.count {
        let slice = scopes_sec.item(bytes, index)?;
        let mut reader = Reader {
            bytes: slice,
            pos: 0,
        };
        let outer = reader.u32()? as usize;
        let outer = match outer {
            0 => global.clone(),
            n => scopes
                .get(n - 1)
                .cloned()
                .ok_or("scope inside one not read yet")?,
        };
        let scope = read_scope_body(&mut reader, outer, &|sid| strings.get(sid))?;
        if reader.remaining() != 0 {
            return Err("bytes after scope");
        }
        scopes.push(scope);
    }
    Ok(scopes)
}

fn verify_all_codes(
    codes_sec: &Section,
    strings: &StringTable<'_>,
    scope_count: usize,
    global: &Scope,
    global_bindings_at_load: u32,
    source_len: usize,
    pending_lexicals: &[BindingParts],
) -> Read<()> {
    let bytes = strings.bytes;
    codes_sec.verify_all_offsets(bytes)?;
    if codes_sec.count == 0 {
        return Err("no code");
    }
    let mut nested_in = vec![false; codes_sec.count];
    for index in 0..codes_sec.count {
        let slice = codes_sec.item(bytes, index)?;
        let mut reader = Reader {
            bytes: slice,
            pos: 0,
        };
        let functions = skim_code(
            &mut reader,
            &SkimCtx {
                index,
                code_count: codes_sec.count,
                string_count: strings.section.count,
                scope_count,
                source_len,
                global,
                global_bindings_at_load,
                pending_lexicals,
                strings,
            },
        )?;
        if reader.remaining() != 0 {
            return Err("bytes after code");
        }
        for function in functions {
            if std::mem::replace(&mut nested_in[function], true) {
                return Err("code nested in two places");
            }
        }
    }
    if nested_in.iter().skip(1).any(|nested| !nested) {
        return Err("code nested nowhere");
    }
    Ok(())
}

struct CachedBuild<'a> {
    bytes: CacheBytes<'a>,
    strings_sec: Section,
    scopes_sec: Section,
    codes_sec: Section,
    preloaded_scopes: Option<Vec<Scope>>,
    global: Scope,
    global_bindings_at_load: u32,
    pending_lexicals: Vec<BindingParts>,
    source_text: &'a SourceText,
    source_len: usize,
    path: Option<&'a Path>,
    verified_eagerly: bool,
}

fn make_cached(build: CachedBuild<'_>) -> Rc<CachedModule> {
    let mut scopes_map = FxHashMap::default();
    if let Some(loaded) = build.preloaded_scopes {
        scopes_map.reserve(loaded.len());
        for (idx, scope) in loaded.into_iter().enumerate() {
            scopes_map.insert((idx + 1) as u32, scope);
        }
    }
    Rc::new(CachedModule {
        bytes: build.bytes.into_buffer(),
        strings_sec: build.strings_sec,
        scopes_sec: build.scopes_sec,
        codes_sec: build.codes_sec,
        strings: RefCell::new(FxHashMap::default()),
        scopes: RefCell::new(scopes_map),
        last_trim_epoch: Cell::new(0),
        global: build.global,
        global_bindings_at_load: build.global_bindings_at_load,
        pending_lexicals: build.pending_lexicals.into_boxed_slice(),
        source_text: build.source_text.clone(),
        source_len: build.source_len,
        path: build.path.map(Path::to_path_buf).into(),
        verified_eagerly: build.verified_eagerly,
    })
}

/// Reads back a module [`write_module`] wrote down from `source_text`, into `realm`. Every code
/// block is checked now; only the module's own is made now, and the rest when their functions
/// are first called.
pub(crate) fn read_module(
    bytes: &[u8],
    source_text: &SourceText,
    path: Option<&Path>,
    realm: &Realm,
    interner: &mut Interner,
    heap: &mut boa_heap::Heap,
) -> Read<(ModuleCode, CompiledModule)> {
    read_module_inner(
        CacheBytes::Borrowed(bytes),
        source_text,
        path,
        realm,
        interner,
        heap,
        true,
    )
}

/// Authenticated zero-copy version of [`read_module`]: verifies the header, section bounds,
/// module metadata, and top-level code block up front, deferring nested function verification
/// and decoding until first call.
pub(crate) fn read_module_authenticated(
    bytes: CodeCacheBuffer,
    source_text: &SourceText,
    path: Option<&Path>,
    realm: &Realm,
    interner: &mut Interner,
    heap: &mut boa_heap::Heap,
) -> Read<(ModuleCode, CompiledModule)> {
    read_module_inner(
        CacheBytes::Buffer(bytes),
        source_text,
        path,
        realm,
        interner,
        heap,
        false,
    )
}

fn read_module_inner(
    bytes: CacheBytes<'_>,
    source_text: &SourceText,
    path: Option<&Path>,
    realm: &Realm,
    interner: &mut Interner,
    heap: &mut boa_heap::Heap,
    eager_verify: bool,
) -> Read<(ModuleCode, CompiledModule)> {
    let slice = bytes.as_slice();
    let mut reader = Reader {
        bytes: slice,
        pos: 0,
    };
    let (global, kind, source_len) = read_header(&mut reader, source_text, realm, eager_verify)?;
    if kind != Kind::Module {
        return Err("not a module's code");
    }
    let strings_sec = Section::read(&mut reader)?;
    let strings = StringTable {
        bytes: slice,
        section: strings_sec,
    };
    let code = read_module_code(&mut reader, &strings, path, interner)?;
    let module_scope_id = reader.u32()?;
    if module_scope_id == 0 {
        return Err("a module scope must be the module's own");
    }
    let count_functions = reader.count(4)?;
    let mut functions = Vec::with_capacity(count_functions);
    let global_bindings_at_load = global.num_bindings();
    for _ in 0..count_functions {
        let index = reader.u32()?;
        let locator = read_locator(&mut reader, &|sid| strings.get(sid))?;
        check_global_binding(&locator, &global, global_bindings_at_load, &[])?;
        functions.push((index, locator));
    }
    let scopes_sec = Section::read(&mut reader)?;
    if (module_scope_id as usize) > scopes_sec.count {
        return Err("no such scope");
    }
    let codes_sec = Section::read(&mut reader)?;
    if codes_sec.count == 0 {
        return Err("no code");
    }
    if reader.remaining() != 0 {
        return Err("bytes after the end");
    }

    let preloaded_scopes = if eager_verify {
        strings.verify_all()?;
        let scopes = verify_all_scopes(slice, &scopes_sec, &strings, &global)?;
        verify_all_codes(
            &codes_sec,
            &strings,
            scopes.len(),
            &global,
            global_bindings_at_load,
            source_len,
            &[],
        )?;
        Some(scopes)
    } else {
        None
    };

    let module = make_cached(CachedBuild {
        bytes,
        strings_sec,
        scopes_sec,
        codes_sec,
        preloaded_scopes,
        global,
        global_bindings_at_load,
        pending_lexicals: Vec::new(),
        source_text,
        source_len,
        path,
        verified_eagerly: eager_verify,
    });
    let module_scope = module.scope(module_scope_id)?;
    let codeblock = HeapBox::new_in(module.code(0, heap)?, heap);
    for (index, _) in &functions {
        match codeblock.constants.get(*index as usize) {
            Some(Constant::Function(_)) => {}
            _ => return Err("a declared function that is not a function constant"),
        }
    }

    Ok((
        code,
        CompiledModule {
            scope: module_scope,
            codeblock,
            functions,
            eager: true,
        },
    ))
}

/// Reads back a script [`write_script`] wrote down from `source_text`, into `realm`, as the code
/// block evaluating the parsed script would run: its own made now, and the code of the
/// functions it declares made when they are first called.
///
/// Any global lexical bindings written with the script are appended to `realm`'s global scope in
/// the withdrawn state only after every byte of the cache entry has been verified, returning their
/// range in the global scope.
pub(crate) fn read_script(
    bytes: &[u8],
    source_text: &SourceText,
    path: Option<&Path>,
    realm: &Realm,
    heap: &mut boa_heap::Heap,
) -> Read<(HeapBox<CodeBlock>, std::ops::Range<u32>)> {
    read_script_inner(
        CacheBytes::Borrowed(bytes),
        source_text,
        path,
        realm,
        heap,
        true,
    )
}

/// Authenticated zero-copy version of [`read_script`]: verifies the header, global lexical
/// declarations, section bounds, and top-level code block up front, deferring nested function
/// verification and decoding until first call.
pub(crate) fn read_script_authenticated(
    bytes: CodeCacheBuffer,
    source_text: &SourceText,
    path: Option<&Path>,
    realm: &Realm,
    heap: &mut boa_heap::Heap,
) -> Read<(HeapBox<CodeBlock>, std::ops::Range<u32>)> {
    read_script_inner(
        CacheBytes::Buffer(bytes),
        source_text,
        path,
        realm,
        heap,
        false,
    )
}

fn read_script_inner(
    bytes: CacheBytes<'_>,
    source_text: &SourceText,
    path: Option<&Path>,
    realm: &Realm,
    heap: &mut boa_heap::Heap,
    eager_verify: bool,
) -> Read<(HeapBox<CodeBlock>, std::ops::Range<u32>)> {
    let slice = bytes.as_slice();
    let mut reader = Reader {
        bytes: slice,
        pos: 0,
    };
    let (global, kind, source_len) = read_header(&mut reader, source_text, realm, eager_verify)?;
    if kind != Kind::Script {
        return Err("not a script's code");
    }
    let strings_sec = Section::read(&mut reader)?;
    let strings = StringTable {
        bytes: slice,
        section: strings_sec,
    };

    let lex_count = reader.count(3)?;
    let mut pending_lexicals = Vec::with_capacity(lex_count);
    let global_bindings_before = global.num_bindings();
    if lex_count > 0 {
        let expected_start = reader.u32()?;
        if global_bindings_before != expected_start {
            return Err("global scope binding count mismatch");
        }
        let mut seen = FxHashSet::default();
        for offset in 0..lex_count {
            let name = strings.get(reader.u32()?)?;
            let index = reader.u32()?;
            let flags = reader.u8()?;
            let expected = expected_start
                .checked_add(offset as u32)
                .ok_or("too many global bindings")?;
            if index != expected {
                return Err("global lexical binding index mismatch");
            }
            if !seen.insert(name.clone()) {
                return Err("duplicate global lexical binding");
            }
            pending_lexicals.push(BindingParts { name, index, flags });
        }
    }
    let global_bindings_at_load = global_bindings_before
        .checked_add(lex_count as u32)
        .ok_or("too many global bindings")?;

    let scopes_sec = Section::read(&mut reader)?;
    let codes_sec = Section::read(&mut reader)?;
    if codes_sec.count == 0 {
        return Err("no code");
    }
    if reader.remaining() != 0 {
        return Err("bytes after the end");
    }

    let preloaded_scopes = if eager_verify {
        strings.verify_all()?;
        let scopes = verify_all_scopes(slice, &scopes_sec, &strings, &global)?;
        verify_all_codes(
            &codes_sec,
            &strings,
            scopes.len(),
            &global,
            global_bindings_at_load,
            source_len,
            &pending_lexicals,
        )?;
        Some(scopes)
    } else {
        None
    };

    let script = make_cached(CachedBuild {
        bytes,
        strings_sec,
        scopes_sec,
        codes_sec,
        preloaded_scopes,
        global: global.clone(),
        global_bindings_at_load,
        pending_lexicals,
        source_text,
        source_len,
        path,
        verified_eagerly: eager_verify,
    });
    let codeblock = HeapBox::new_in(script.code(0, heap)?, heap);
    let range = if script.pending_lexicals.is_empty() {
        0..0
    } else {
        global.append_withdrawn(&script.pending_lexicals)?
    };
    Ok((codeblock, range))
}

fn check_register_count(flags: CodeBlockFlags, register_count: u32) -> Read<()> {
    if register_count > MAX_REGISTERS {
        return Err("too many registers");
    }
    let is_async = flags.contains(CodeBlockFlags::IS_ASYNC);
    let implicit = match (is_async, flags.contains(CodeBlockFlags::IS_GENERATOR)) {
        (true, true) => 5,
        (true, false) => 4,
        _ => 1,
    };
    if register_count < implicit {
        return Err("fewer registers than the frame uses");
    }
    Ok(())
}

fn read_source_map(reader: &mut Reader<'_>, collect: bool) -> Read<(u32, Box<[u8]>)> {
    let count = reader.count(1)?;
    let count_u32 = u32::try_from(count).map_err(|_| "source map too large")?;
    let payload_start = reader.pos;
    let mut prev_pc: u32 = 0;
    let mut prev_line: i64 = 1;
    let mut prev_col: i64 = 1;
    for _ in 0..count {
        let head = reader.u64()?;
        let tag = head & 0b11;
        let delta_pc = u32::try_from(head >> 2).map_err(|_| "source map pc out of range")?;
        let pc = prev_pc
            .checked_add(delta_pc)
            .ok_or("source map pc overflows")?;
        prev_pc = pc;
        match tag {
            0 => {}
            1 => {
                let dc = zigzag_decode(reader.u64()?);
                let col = prev_col
                    .checked_add(dc)
                    .ok_or("source map column overflows")?;
                let line_u32 = u32::try_from(prev_line).map_err(|_| "position out of range")?;
                let col_u32 = u32::try_from(col).map_err(|_| "position out of range")?;
                if line_u32 == 0 || col_u32 == 0 {
                    return Err("position at line or column 0");
                }
                prev_col = col;
            }
            2 => {
                let dl = zigzag_decode(reader.u64()?);
                let dc = zigzag_decode(reader.u64()?);
                let line = prev_line
                    .checked_add(dl)
                    .ok_or("source map line overflows")?;
                let col = prev_col
                    .checked_add(dc)
                    .ok_or("source map column overflows")?;
                let line_u32 = u32::try_from(line).map_err(|_| "position out of range")?;
                let col_u32 = u32::try_from(col).map_err(|_| "position out of range")?;
                if line_u32 == 0 || col_u32 == 0 {
                    return Err("position at line or column 0");
                }
                prev_line = line;
                prev_col = col;
            }
            _ => return Err("unknown source map tag"),
        }
    }
    let encoded = if collect && count > 0 {
        reader.bytes[payload_start..reader.pos]
            .to_vec()
            .into_boxed_slice()
    } else {
        Box::default()
    };
    Ok((count_u32, encoded))
}

struct SkimCtx<'a> {
    index: usize,
    code_count: usize,
    string_count: usize,
    scope_count: usize,
    source_len: usize,
    global: &'a Scope,
    global_bindings_at_load: u32,
    pending_lexicals: &'a [BindingParts],
    strings: &'a StringTable<'a>,
}

/// Checks the record of a code block without materializing it, returning the child code indices
/// nested in it.
fn skim_code(reader: &mut Reader<'_>, ctx: &SkimCtx<'_>) -> Read<Vec<usize>> {
    let flags = u16::try_from(reader.u32()?).map_err(|_| "unknown code flags")?;
    let flags = CodeBlockFlags::from_bits(flags).ok_or("unknown code flags")?;
    let _length = reader.u32()?;
    let _parameter_length = reader.u32()?;
    match reader.u8()? {
        0..=2 => {}
        _ => return Err("unknown this mode"),
    }
    if (reader.u32()? as usize) >= ctx.string_count {
        return Err("no such string");
    }
    if reader.bool()? {
        let start = usize::try_from(reader.u64()?).map_err(|_| "span out of range")?;
        let end = usize::try_from(reader.u64()?).map_err(|_| "span out of range")?;
        if start > end || end > ctx.source_len {
            return Err("a span outside the source text");
        }
    }
    let _ = u16::try_from(reader.u32()?).map_err(|_| "expected_properties out of range")?;

    let register_count = reader.u32()?;
    check_register_count(flags, register_count)?;
    for _ in 0..reader.count(1)? {
        reader.u32()?;
    }
    let (starts, indices) = verify_bytecode(reader.bytes()?, register_count)?;

    let n = reader.count(2)?;
    let mut kinds = Vec::with_capacity(n);
    let mut functions = Vec::new();
    for _ in 0..n {
        let kind = reader.u8()?;
        match kind {
            0 => {
                if (reader.u32()? as usize) >= ctx.string_count {
                    return Err("no such string");
                }
            }
            1 => {
                let function = reader.u32()? as usize;
                if function <= ctx.index || function >= ctx.code_count {
                    return Err("a function constant that is not nested after its code");
                }
                functions.push(function);
            }
            2 => {
                let digits = std::str::from_utf8(reader.bytes()?).map_err(|_| "bad bigint")?;
                JsBigInt::from_string_radix(digits, 16).ok_or("bad bigint")?;
            }
            3 => {
                if (reader.u32()? as usize) > ctx.scope_count {
                    return Err("no such scope");
                }
            }
            _ => return Err("unknown constant"),
        }
        kinds.push(kind);
    }

    let bindings = reader.count(4)?;
    for _ in 0..bindings {
        let name_id = reader.u32()?;
        if (name_id as usize) >= ctx.string_count {
            return Err("no such string");
        }
        let scope = reader.u32()?;
        let binding_index = reader.u32()?;
        let unique = reader.u32()?;
        if scope <= 1 {
            let locator =
                BindingLocator::from_parts(ctx.strings.get(name_id)?, scope, binding_index, unique);
            check_global_binding(
                &locator,
                ctx.global,
                ctx.global_bindings_at_load,
                ctx.pending_lexicals,
            )?;
        }
    }

    let len = starts.len();
    let is_start = |address: u32| starts.get(address as usize).copied().unwrap_or(false);
    for _ in 0..reader.count(3)? {
        let start = reader.u32()?;
        let end = reader.u32()?;
        reader.u32()?;
        if start > end || !is_start(end) || (start as usize) > len {
            return Err("an exception handler outside the code");
        }
    }

    let ics = reader.count(1)?;
    for _ in 0..ics {
        if (reader.u32()? as usize) >= ctx.string_count {
            return Err("no such string");
        }
    }
    let obj_lits = decode_object_literals(reader, ctx.string_count, None)?.0;
    let arr_lits = decode_array_literals(reader, ctx.string_count, None)?.0;
    drop(read_source_map(reader, false)?);

    let kind_of = |index: u32| kinds.get(index as usize).copied();
    for _ in 0..reader.count(1)? {
        if kind_of(reader.u32()?) != Some(0) {
            return Err("a global name that is not a string constant");
        }
    }
    for _ in 0..reader.count(2)? {
        let name = reader.u32()?;
        let function = reader.u32()?;
        if kind_of(name) != Some(0) || kind_of(function) != Some(1) {
            return Err("a global function that is not a function constant");
        }
    }
    for _ in 0..reader.count(1)? {
        if kind_of(reader.u32()?) != Some(0) {
            return Err("a global name that is not a string constant");
        }
    }
    let feedback_metadata = decode_feedback_metadata(reader)?;
    check_indices(
        &indices,
        &kinds,
        [bindings, ics, obj_lits, arr_lits],
        &feedback_metadata,
    )?;
    Ok(functions)
}

fn decode_str(
    reader: &mut Reader<'_>,
    string_count: usize,
    get: Option<&dyn Fn(u32) -> Read<JsString>>,
) -> Read<Option<JsString>> {
    let id = reader.u32()?;
    if let Some(f) = get {
        Ok(Some(f(id)?))
    } else if (id as usize) < string_count {
        Ok(None)
    } else {
        Err("no such string")
    }
}

fn decode_object_literals(
    reader: &mut Reader<'_>,
    string_count: usize,
    get: Option<&dyn Fn(u32) -> Read<JsString>>,
) -> Read<(usize, Box<[ObjectLiteralSite]>)> {
    let count = reader.count(1)?;
    let mut sites = Vec::new();
    for _ in 0..count {
        let n = reader.count(1)?;
        if !(1..=64).contains(&n) {
            return Err("invalid object literal key count");
        }
        let mut keys = Vec::new();
        for _ in 0..n {
            if let Some(s) = decode_str(reader, string_count, get)? {
                keys.push(s);
            }
        }
        if get.is_some() {
            sites.push(ObjectLiteralSite::new(keys.into_boxed_slice()));
        }
    }
    Ok((count, sites.into_boxed_slice()))
}

fn decode_array_literals(
    reader: &mut Reader<'_>,
    string_count: usize,
    get: Option<&dyn Fn(u32) -> Read<JsString>>,
) -> Read<(usize, Box<[ArrayLiteralSite]>)> {
    let count = reader.count(1)?;
    let mut sites = Vec::new();
    for _ in 0..count {
        let n = reader.count(1)?;
        if !(1..=1024).contains(&n) {
            return Err("invalid array literal element count");
        }
        let mut elems = Vec::new();
        for _ in 0..n {
            let elem = match reader.u8()? {
                0 => ArrayLiteralElement::Hole,
                1 => ArrayLiteralElement::Int32(reader.u32()?.cast_signed()),
                2 => ArrayLiteralElement::Float64(f64::from_bits(reader.u64()?)),
                3 => ArrayLiteralElement::Bool(reader.bool()?),
                4 => ArrayLiteralElement::Null,
                5 => ArrayLiteralElement::Undefined,
                6 => decode_str(reader, string_count, get)?
                    .map_or(ArrayLiteralElement::Undefined, ArrayLiteralElement::String),
                _ => return Err("unknown array literal element tag"),
            };
            if get.is_some() {
                elems.push(elem);
            }
        }
        if get.is_some() {
            sites.push(ArrayLiteralSite::new(elems.into_boxed_slice()));
        }
    }
    Ok((count, sites.into_boxed_slice()))
}

fn decode_feedback_metadata(
    reader: &mut Reader<'_>,
) -> Read<crate::vm::feedback::FeedbackMetadata> {
    let count = reader.u32()? as usize;
    if count > reader.remaining() {
        return Err("feedback metadata exceeds code record");
    }
    let mut slots = Vec::with_capacity(count);
    for _ in 0..count {
        let raw = reader.u8()?;
        let kind =
            boa_jit_abi::FeedbackSlotKind::from_u8(raw).ok_or("unknown feedback slot kind")?;
        slots.push(kind);
    }
    Ok(crate::vm::feedback::FeedbackMetadata::from_slots(
        slots.into_boxed_slice(),
    ))
}

/// Checks each index the instructions hold against the table their instruction reads it from:
/// `kinds` the kinds of the constants (0 a string, 1 a function, 2 a bigint, 3 a scope), how
/// many bindings, inline caches, object literal sites, and array literal sites there are, and
/// the feedback metadata slot kinds.
fn check_indices(
    indices: &[(Table, u32)],
    kinds: &[u8],
    counts: [usize; 4],
    feedback: &crate::vm::feedback::FeedbackMetadata,
) -> Read<()> {
    for (table, value) in indices {
        let value_usize = *value as usize;
        let fits = match table {
            Table::Binding => value_usize < counts[0],
            Table::InlineCache => value_usize < counts[1],
            Table::ObjectLiteral => value_usize < counts[2],
            Table::ArrayLiteral => value_usize < counts[3],
            Table::String => kinds.get(value_usize) == Some(&0),
            Table::Function => kinds.get(value_usize) == Some(&1),
            Table::StringOrBigInt => matches!(kinds.get(value_usize), Some(0 | 2)),
            Table::Scope => kinds.get(value_usize) == Some(&3),
            Table::Feedback(expected) => feedback.kind(*value) == Some(*expected),
        };
        if !fits {
            return Err("an instruction's index outside its table, or of the wrong kind");
        }
    }
    Ok(())
}

/// What an index operand of an instruction indexes: a table of its code block, or a kind of
/// constant.
#[derive(Debug, Clone, Copy)]
enum Table {
    Binding,
    InlineCache,
    ObjectLiteral,
    ArrayLiteral,
    String,
    StringOrBigInt,
    Function,
    Scope,
    Feedback(boa_jit_abi::FeedbackSlotKind),
}

/// What an index operand (or plain `u32`) of an instruction is, as the handlers in `vm/opcode`
/// read it.
enum Use {
    /// An index into one of the code block's tables.
    Index(Table),
    /// A register, held as a plain number.
    Register,
    /// A count or a flag: nothing it could reach outside.
    Plain,
}

/// What the operand `field` of `opcode` is; `None` for one this verifier does not know, which
/// refuses the code rather than run what it cannot check.
fn operand_use(opcode: Opcode, field: &str) -> Option<Use> {
    Some(match (opcode, field) {
        (_, "binding_index") | (Opcode::ThisForObjectEnvironmentName, "index") => {
            Use::Index(Table::Binding)
        }
        (_, "ic_index") => Use::Index(Table::InlineCache),
        (_, "scope_index") => Use::Index(Table::Scope),
        (_, "name_index" | "pattern_index" | "flags_index" | "message" | "name_indices")
        | (Opcode::InPrivate | Opcode::ThrowMutateImmutable, "index") => Use::Index(Table::String),
        (Opcode::StoreLiteral, "index") => Use::Index(Table::StringOrBigInt),
        (Opcode::GetFunction, "index") => Use::Index(Table::Function),
        (Opcode::GetFunction, "slot") => {
            Use::Index(Table::Feedback(boa_jit_abi::FeedbackSlotKind::Closure))
        }
        (Opcode::CallReg | Opcode::ConstructReg, "slot") => {
            Use::Index(Table::Feedback(boa_jit_abi::FeedbackSlotKind::Call))
        }
        (
            Opcode::Add
            | Opcode::Sub
            | Opcode::Div
            | Opcode::Mul
            | Opcode::Mod
            | Opcode::Pow
            | Opcode::ShiftRight
            | Opcode::ShiftLeft
            | Opcode::UnsignedShiftRight
            | Opcode::BitOr
            | Opcode::BitAnd
            | Opcode::BitXor,
            "slot",
        ) => Use::Index(Table::Feedback(boa_jit_abi::FeedbackSlotKind::BinaryOp)),
        (
            Opcode::Eq
            | Opcode::StrictEq
            | Opcode::NotEq
            | Opcode::StrictNotEq
            | Opcode::GreaterThan
            | Opcode::GreaterThanOrEq
            | Opcode::LessThan
            | Opcode::LessThanOrEq
            | Opcode::JumpIfNotLessThan
            | Opcode::JumpIfNotLessThanOrEqual
            | Opcode::JumpIfNotGreaterThan
            | Opcode::JumpIfNotGreaterThanOrEqual,
            "slot",
        ) => Use::Index(Table::Feedback(boa_jit_abi::FeedbackSlotKind::Compare)),
        (
            Opcode::GetNameGlobal
            | Opcode::GetLengthProperty
            | Opcode::GetPropertyByName
            | Opcode::GetPropertyByNameWithThis
            | Opcode::GetPropertyByValue
            | Opcode::GetPropertyByValuePush
            | Opcode::SetPropertyByName
            | Opcode::SetPropertyByNameWithThis
            | Opcode::SetPropertyByValue,
            "slot",
        ) => Use::Index(Table::Feedback(boa_jit_abi::FeedbackSlotKind::Ic)),
        (Opcode::StoreObjectLiteral, "index") => Use::Index(Table::ObjectLiteral),
        (Opcode::StoreArrayLiteral, "index") => Use::Index(Table::ArrayLiteral),
        (Opcode::JumpTable, "index") | (Opcode::TemplateCreate, "values") => Use::Register,
        (_, "argument_count" | "done" | "is_anonymous_function" | "phase" | "prefix")
        | (Opcode::GetArgument | Opcode::InitInObjectSlot, "index") => Use::Plain,
        _ => return None,
    })
}

/// Where instructions start, and the table indices they hold.
type Verified = (Vec<bool>, Vec<(Table, u32)>);

fn verify_bytecode(bytes: &[u8], register_count: u32) -> Read<Verified> {
    let len = bytes.len();
    if len == 0 || len > u32::MAX as usize {
        return Err("no bytecode, or too much");
    }
    let mut starts = vec![false; len];
    let mut targets = Vec::new();
    let mut indices = Vec::new();
    let mut pc = 0;
    let mut last = None;
    while pc < len {
        starts[pc] = true;
        let opcode = Opcode::decode(bytes[pc]);
        if opcode.as_str() == "Reserved" {
            return Err("a reserved opcode");
        }
        let mut operand_err: Option<Refused> = None;
        let mut last_reg: Option<u32> = None;
        let (decoded, next) = Bytecode::check_instruction_in(bytes, pc, &mut |operand| {
            if operand_err.is_some() {
                return;
            }
            match operand {
                Operand::Register(register) => {
                    if register >= register_count {
                        operand_err = Some("a register outside the frame");
                    }
                    last_reg = Some(register);
                }
                Operand::Address(address) => targets.push(address),
                Operand::Index { field, value } => match operand_use(opcode, field) {
                    Some(Use::Index(table)) => indices.push((table, value)),
                    Some(Use::Register) if value >= register_count => {
                        operand_err = Some("a register outside the frame");
                    }
                    Some(Use::Plain)
                        if matches!(opcode, Opcode::CallReg | Opcode::ConstructReg)
                            && field == "argument_count" =>
                    {
                        let end = last_reg.and_then(|start| start.checked_add(value));
                        if end.is_none_or(|end| end > register_count) {
                            operand_err = Some("call argument register range outside the frame");
                        }
                    }
                    Some(Use::Plain | Use::Register) => {}
                    None => operand_err = Some("an operand the verifier does not know"),
                },
            }
        })
        .ok_or("an instruction cut short")?;
        if let Some(err) = operand_err {
            return Err(err);
        }
        last = Some(decoded);
        pc = next;
    }
    if !matches!(last, Some(Opcode::Return)) {
        return Err("code that does not end with a return");
    }
    if !targets
        .iter()
        .all(|target| starts.get(*target as usize).copied().unwrap_or(false))
    {
        return Err("a jump to the middle of an instruction or past the end");
    }
    Ok((starts, indices))
}

struct ReadCodeCtx<'a> {
    index: usize,
    code_count: usize,
    scope_count: usize,
    source_len: usize,
    verify: bool,
    global: &'a Scope,
    global_bindings_at_load: u32,
    pending_lexicals: &'a [BindingParts],
}

fn read_code(
    reader: &mut Reader<'_>,
    ctx: &ReadCodeCtx<'_>,
    get_string: &dyn Fn(u32) -> Read<JsString>,
    scope_ref: &dyn Fn(u32) -> Read<Scope>,
) -> Read<RawCode> {
    let stub = read_stub_header(reader, ctx.source_len, get_string)?;
    let register_count = reader.u32()?;
    if ctx.verify {
        check_register_count(stub.flags, register_count)?;
    }
    let n = reader.count(1)?;
    let mut mapped = ThinVec::with_capacity(n);
    for _ in 0..n {
        mapped.push(reader.u32()?.checked_sub(1));
    }
    let bytecode_slice = reader.bytes()?;
    let verified = if ctx.verify {
        Some(verify_bytecode(bytecode_slice, register_count)?)
    } else {
        None
    };
    let bytecode = bytecode_slice.to_vec().into_boxed_slice();

    let n = reader.count(2)?;
    let mut constants = Vec::with_capacity(n);
    let mut kinds = if ctx.verify {
        Vec::with_capacity(n)
    } else {
        Vec::new()
    };
    for _ in 0..n {
        let kind = reader.u8()?;
        let constant = match kind {
            0 => RawConstant::String(get_string(reader.u32()?)?),
            1 => {
                let function = reader.u32()? as usize;
                if function <= ctx.index || function >= ctx.code_count {
                    return Err("a function constant that is not nested after its code");
                }
                RawConstant::Function(function)
            }
            2 => {
                let digits = std::str::from_utf8(reader.bytes()?).map_err(|_| "bad bigint")?;
                RawConstant::BigInt(JsBigInt::from_string_radix(digits, 16).ok_or("bad bigint")?)
            }
            3 => {
                let scope_id = reader.u32()?;
                if (scope_id as usize) > ctx.scope_count {
                    return Err("no such scope");
                }
                RawConstant::Scope(scope_ref(scope_id)?)
            }
            _ => return Err("unknown constant"),
        };
        if ctx.verify {
            kinds.push(kind);
        }
        constants.push(constant);
    }

    let n = reader.count(4)?;
    let mut bindings = Vec::with_capacity(n);
    for _ in 0..n {
        let locator = read_locator(reader, get_string)?;
        if ctx.verify {
            let (_, scope, _, _) = locator.parts();
            if scope <= 1 {
                check_global_binding(
                    &locator,
                    ctx.global,
                    ctx.global_bindings_at_load,
                    ctx.pending_lexicals,
                )?;
            }
        }
        bindings.push(locator);
    }

    let n = reader.count(3)?;
    let mut handlers = ThinVec::with_capacity(n);
    for _ in 0..n {
        let start = reader.u32()?;
        let end = reader.u32()?;
        let environment_count = reader.u32()?;
        if let Some((ref starts, _)) = verified {
            let is_start = starts.get(end as usize).copied().unwrap_or(false);
            if start > end || !is_start || (start as usize) > starts.len() {
                return Err("an exception handler outside the code");
            }
        }
        handlers.push(Handler {
            start: Address::new(start),
            end: Address::new(end),
            environment_count,
        });
    }

    let n = reader.count(1)?;
    let mut ic = Vec::with_capacity(n);
    for _ in 0..n {
        ic.push(get_string(reader.u32()?)?);
    }
    let object_literals = decode_object_literals(reader, usize::MAX, Some(get_string))?.1;
    let array_literals = decode_array_literals(reader, usize::MAX, Some(get_string))?.1;

    let (source_map_count, source_map_encoded) = read_source_map(reader, true)?;

    let n = reader.count(1)?;
    let mut global_lexs = Vec::with_capacity(n);
    for _ in 0..n {
        let index = reader.u32()?;
        if ctx.verify && kinds.get(index as usize).copied() != Some(0) {
            return Err("a global name that is not a string constant");
        }
        global_lexs.push(index);
    }
    let n = reader.count(2)?;
    let mut global_fns = Vec::with_capacity(n);
    for _ in 0..n {
        let name_index = reader.u32()?;
        let function_index = reader.u32()?;
        if ctx.verify
            && (kinds.get(name_index as usize).copied() != Some(0)
                || kinds.get(function_index as usize).copied() != Some(1))
        {
            return Err("a global function that is not a function constant");
        }
        global_fns.push(GlobalFunctionBinding {
            name_index,
            function_index,
        });
    }
    let n = reader.count(1)?;
    let mut global_vars = Vec::with_capacity(n);
    for _ in 0..n {
        let index = reader.u32()?;
        if ctx.verify && kinds.get(index as usize).copied() != Some(0) {
            return Err("a global name that is not a string constant");
        }
        global_vars.push(index);
    }
    let feedback_metadata = decode_feedback_metadata(reader)?;
    if let Some((_, ref indices)) = verified {
        let counts = [
            bindings.len(),
            ic.len(),
            object_literals.len(),
            array_literals.len(),
        ];
        check_indices(indices, &kinds, counts, &feedback_metadata)?;
    }

    Ok(RawCode {
        stub,
        register_count,
        mapped_arguments_binding_indices: mapped,
        bytecode,
        constants,
        bindings: bindings.into_boxed_slice(),
        handlers,
        ic: ic.into_boxed_slice(),
        object_literals,
        array_literals,
        source_map_count,
        source_map_encoded,
        global_lexs: global_lexs.into_boxed_slice(),
        global_fns: global_fns.into_boxed_slice(),
        global_vars: global_vars.into_boxed_slice(),
        feedback_metadata,
    })
}

fn check_global_binding(
    locator: &BindingLocator,
    global: &Scope,
    global_bindings_at_load: u32,
    pending_lexicals: &[BindingParts],
) -> Read<()> {
    let (name, scope, index, _) = locator.parts();
    match scope {
        // On the global object: neither bindings already present when this script/module loaded
        // nor its own global lexical declarations may bind the name (later scripts may add new
        // global lexicals at indices >= `global_bindings_at_load`).
        0 => {
            let shadowed_at_load = global
                .get_binding(&name)
                .is_some_and(|binding| binding.binding_index() < global_bindings_at_load);
            if shadowed_at_load || pending_lexicals.iter().any(|b| b.name == name) {
                return Err("a global the global scope now binds");
            }
        }
        // In the global scope: it must be bound there still, at the same index within the scope
        // prefix present when this script/module loaded (or in its own pending global lexicals).
        1 => {
            let existing = index < global_bindings_at_load
                && global.get_binding(&name).is_some_and(|binding| {
                    binding.binding_index() == index
                        && binding.scope() == boa_ast::scope::BindingLocatorScope::GlobalDeclarative
                });
            let pending = pending_lexicals
                .iter()
                .any(|binding| binding.name == name && binding.index == index);
            if !existing && !pending {
                return Err("a global binding that is not where it was");
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Table, check_indices, verify_bytecode};
    use crate::spanned_source_text::{source_digest_u16, source_digest_utf8};
    use crate::vm::opcode::{BytecodeEmitter, IndexOperand, RegisterOperand};
    use thin_vec::thin_vec;

    fn bytes(emit: impl FnOnce(&mut BytecodeEmitter)) -> Box<[u8]> {
        let mut emitter = BytecodeEmitter::new();
        emit(&mut emitter);
        emitter.emit_return();
        emitter.into_bytecode().bytes
    }

    #[test]
    fn index_operands_are_checked_against_their_tables() {
        let code = bytes(|e| {
            e.emit_get_name(RegisterOperand::new(0), IndexOperand::new(1));
            e.emit_store_literal(RegisterOperand::new(0), IndexOperand::new(0));
            e.emit_get_function(
                RegisterOperand::new(0),
                IndexOperand::new(1),
                IndexOperand::new(0),
            );
        });
        let (_, indices) = verify_bytecode(&code, 1).unwrap();
        let fb_closure = crate::vm::feedback::FeedbackMetadata::from_slots(
            vec![boa_jit_abi::FeedbackSlotKind::Closure].into_boxed_slice(),
        );
        let fb_empty = crate::vm::feedback::FeedbackMetadata::default();
        assert!(matches!(
            indices.as_slice(),
            [
                (Table::Binding, 1),
                (Table::StringOrBigInt, 0),
                (Table::Function, 1),
                (Table::Feedback(boa_jit_abi::FeedbackSlotKind::Closure), 0)
            ]
        ));
        assert!(check_indices(&indices, &[0, 1], [2, 0, 0, 0], &fb_closure).is_ok());
        assert!(
            check_indices(&indices, &[0, 1], [2, 0, 0, 0], &fb_empty).is_err(),
            "missing feedback slot"
        );
        assert!(
            check_indices(&indices, &[0, 1], [1, 0, 0, 0], &fb_closure).is_err(),
            "binding 1 of 1"
        );
        assert!(
            check_indices(&indices, &[1, 1], [2, 0, 0, 0], &fb_closure).is_err(),
            "a literal that is a function"
        );
        assert!(
            check_indices(&indices, &[0, 0], [2, 0, 0, 0], &fb_closure).is_err(),
            "a function that is a string"
        );

        let lit_code = bytes(|e| {
            e.emit_store_object_literal(RegisterOperand::new(0), IndexOperand::new(0));
            e.emit_init_in_object_slot(
                RegisterOperand::new(0),
                RegisterOperand::new(0),
                IndexOperand::new(0),
            );
            e.emit_store_array_literal(RegisterOperand::new(0), IndexOperand::new(0));
        });
        let (_, lit_indices) = verify_bytecode(&lit_code, 1).expect("valid literal bytecode");
        assert!(matches!(
            lit_indices.as_slice(),
            [(Table::ObjectLiteral, 0), (Table::ArrayLiteral, 0)]
        ));
        assert!(check_indices(&lit_indices, &[], [0, 0, 1, 1], &fb_empty).is_ok());
        assert!(check_indices(&lit_indices, &[], [0, 0, 0, 1], &fb_empty).is_err());
        assert!(check_indices(&lit_indices, &[], [0, 0, 1, 0], &fb_empty).is_err());
    }

    #[test]
    fn registers_held_as_numbers_are_checked() {
        let jump = bytes(|e| e.emit_jump_table(5, thin_vec![]));
        assert!(verify_bytecode(&jump, 6).is_ok());
        assert!(verify_bytecode(&jump, 5).is_err());
        let template =
            bytes(|e| e.emit_template_create(0, RegisterOperand::new(0), thin_vec![0, 9]));
        assert!(verify_bytecode(&template, 10).is_ok());
        assert!(verify_bytecode(&template, 9).is_err());
    }

    #[test]
    fn reserved_opcodes_are_refused() {
        let reserved = (0..=u8::MAX)
            .find(|op| crate::vm::opcode::Opcode::decode(*op).as_str() == "Reserved")
            .expect("the opcode table has reserved slots");
        let code = [reserved, crate::vm::opcode::Opcode::Return as u8];
        assert_eq!(verify_bytecode(&code, 1).unwrap_err(), "a reserved opcode");
    }

    #[test]
    fn source_digest_utf8_matches_utf16() {
        let samples = [
            "",
            "a",
            "ab",
            "abc",
            "abcd",
            "abcde",
            "const x = 1; // ascii only 1234567890",
            "const msg = '你好世界';",
            "a😀b",
            "😀😀😀😀x",
            "const prefix = 'abcdef'; const emoji = '🚀✨中文'; const tail = 42;",
        ];
        for s in samples {
            let units: Vec<u16> = s.encode_utf16().collect();
            assert_eq!(
                source_digest_utf8(s),
                source_digest_u16(&units),
                "mismatch for {s:?}"
            );
        }
    }
}
