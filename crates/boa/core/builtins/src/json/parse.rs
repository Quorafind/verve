//! The reader `JSON.parse` builds its values with.
//!
//! A JSON text is read once, straight from its code units into the values it describes, instead of
//! being validated by one parser and then read again by the script parser and the bytecode
//! compiler. Containers are kept on an explicit stack, so nested text costs heap, not Rust stack.
//! A reviver asks for the text each primitive came from, so the reader can also keep a
//! [`JsonNode`] tree beside the values: the text of every primitive, the members of every
//! container.

use boa_jit_abi::{ElementsKind, ObjectFlags};
use rustc_hash::FxHashMap;

use boa_core::{
    Context, JsError, JsNativeError, JsResult, JsString, JsValue,
    builtins::{Array, OrdinaryObject},
    heap::TracedValue,
    object::{
        JsObject,
        cell::{alloc_ordinary_cell_in, cell_set_inobject},
        cell_to_js_object,
        elements::Elements,
        shape::{
            Shape,
            slot::SlotAttributes,
            v2::{ShapeCell, TempRoot},
        },
        string_cell::{MAX_HEAP_STRING_BYTES, alloc_traced_latin1_in},
    },
    property::PropertyKey,
    string::{JsStr, JsStrVariant, StaticJsStrings},
};

/// A text at most this long is quoted whole by an `Unexpected token` message.
const QUOTE_WHOLE: usize = 20;
/// Code units quoted before a token in a longer text.
const QUOTE_BEFORE: usize = 10;
/// Maximum number of cached unescaped Latin-1 object keys per `JSON.parse` call.
const MAX_KEY_CACHE: usize = 256;
/// Maximum byte length of a Latin-1 key eligible for `key_cache`.
const MAX_CACHED_KEY_LEN: usize = 64;
/// Maximum number of properties eligible for direct shared-shape in-object allocation.
const MAX_FAST_OBJECT_PROPS: usize = 64;
/// Maximum number of recent object key-layout shapes cached per `JSON.parse` call.
const MAX_SHAPE_CACHE: usize = 8;
/// Default writable/enumerable/configurable attributes for JSON data properties.
const JSON_PROP_ATTRS: SlotAttributes = SlotAttributes::WRITABLE
    .union(SlotAttributes::ENUMERABLE)
    .union(SlotAttributes::CONFIGURABLE);

/// The code units of a text, in the Latin-1 or UTF-16 form it is stored as.
struct Units<'a> {
    inner: JsStrVariant<'a>,
}

impl<'a> Units<'a> {
    #[inline]
    fn len(&self) -> usize {
        match self.inner {
            JsStrVariant::Latin1(bytes) => bytes.len(),
            JsStrVariant::Utf16(units) => units.len(),
        }
    }

    #[inline]
    fn as_latin1(&self) -> Option<&'a [u8]> {
        match self.inner {
            JsStrVariant::Latin1(bytes) => Some(bytes),
            JsStrVariant::Utf16(_) => None,
        }
    }

    #[inline]
    fn at(&self, index: usize) -> u16 {
        match self.inner {
            JsStrVariant::Latin1(bytes) => u16::from(bytes[index]),
            JsStrVariant::Utf16(units) => units[index],
        }
    }

    #[inline]
    fn slice(&self, start: usize, end: usize) -> JsStr<'a> {
        match self.inner {
            JsStrVariant::Latin1(bytes) => JsStr::latin1(&bytes[start..end]),
            JsStrVariant::Utf16(units) => JsStr::utf16(&units[start..end]),
        }
    }

    fn units(&self, start: usize, end: usize) -> Vec<u16> {
        (start..end).map(|index| self.at(index)).collect()
    }
}

/// What was read for a value, kept for the reviver of `JSON.parse`: the text a primitive came from
/// and the value it produced, and the members of a container in the order they were read.
#[derive(Debug)]
pub(super) enum JsonNode {
    Primitive {
        source: JsString,
        value: JsValue,
    },
    Array(Vec<JsonNode>),
    /// By key, so that the reviver finds a member in constant time; a repeated key keeps the
    /// last member, as the object does.
    Object(FxHashMap<JsString, JsonNode>),
}

impl Drop for JsonNode {
    /// Takes a deep tree apart on the heap: the drop glue would recurse once per level.
    fn drop(&mut self) {
        let mut pending = Vec::new();
        self.take_children(&mut pending);
        while let Some(mut node) = pending.pop() {
            node.take_children(&mut pending);
        }
    }
}

impl JsonNode {
    fn take_children(&mut self, into: &mut Vec<JsonNode>) {
        match self {
            Self::Primitive { .. } => {}
            Self::Array(children) => into.append(children),
            Self::Object(members) => into.extend(members.drain().map(|(_, node)| node)),
        }
    }
}

/// A parsed JSON value prior to container materialization.
///
/// On the non-reviver fast path, short unescaped Latin-1 strings (`2..=MAX_HEAP_STRING_BYTES`) are
/// kept as zero-copy slices borrowing the rooted JSON input until written directly into a nursery
/// `StringCell` inside an object slot or dense array element — avoiding external `malloc`/`free`
/// and GC finalizer registration while remaining 100% Moving-GC safe.
enum ParsedVal<'a> {
    Js(JsValue),
    ShortLatin1(&'a [u8]),
}

impl ParsedVal<'_> {
    #[inline]
    fn into_js_value(self) -> JsValue {
        match self {
            Self::Js(v) => v,
            Self::ShortLatin1(slice) => JsString::from(JsStr::latin1(slice)).into(),
        }
    }

    #[inline]
    fn into_traced_in(self, heap: &mut boa_heap::Heap) -> TracedValue {
        match self {
            Self::Js(v) => TracedValue::from_js_value(v),
            Self::ShortLatin1(slice) => alloc_traced_latin1_in(slice, heap),
        }
    }
}

/// Cached object key layout and pre-formatted `"<key>":` raw prefixes for fast speculative matching.
struct ShapeCacheEntry {
    keys: Vec<JsString>,
    raw_key_colons: Vec<Box<[u8]>>,
    shape: Shape,
    /// Number of active `Container::FastObject` frames currently referencing this slot.
    /// A slot with `active_refs > 0` must never be evicted by nested objects.
    active_refs: u32,
}

/// A container whose members are still being read. `nodes` stays empty unless the reader keeps
/// the tree.
enum Container {
    Array {
        base: usize,
        nodes: Vec<JsonNode>,
    },
    Object {
        base: usize,
        /// The key of the member being read, once it has been read and its value has not.
        key: Option<JsString>,
        nodes: FxHashMap<JsString, JsonNode>,
    },
    /// Speculative MRU shape-matched object streaming values into `val_scratch[base..]` without
    /// `key_cache` lookups or `JsString` clones; demotes seamlessly to `Object` on any mismatch.
    FastObject {
        base: usize,
        cache_idx: usize,
        next_field: usize,
    },
}

pub(super) struct Reader<'a> {
    input: Units<'a>,
    pos: usize,
    /// Whether a [`JsonNode`] tree is kept beside the values.
    keep_nodes: bool,
    /// Reuses `JsString` allocations for repeated unescaped Latin-1 property keys.
    key_cache: FxHashMap<&'a [u8], JsString>,
    /// Small ring cache mapping recently seen object key layouts to their shared [`Shape`].
    shape_cache: Vec<ShapeCacheEntry>,
    shape_cache_next: usize,
    /// Index of the most recently matched/inserted [`ShapeCacheEntry`] for O(1) MRU speculation.
    last_shape_idx: usize,
    /// Flat reusable scratch buffers eliminating per-container `Vec` heap allocations.
    elem_scratch: Vec<ParsedVal<'a>>,
    prop_scratch: Vec<(JsString, ParsedVal<'a>)>,
    val_scratch: Vec<ParsedVal<'a>>,
}

impl<'a> Reader<'a> {
    pub(super) fn new(text: JsStr<'a>) -> Self {
        Self {
            input: Units {
                inner: text.variant(),
            },
            pos: 0,
            keep_nodes: false,
            key_cache: FxHashMap::default(),
            shape_cache: Vec::new(),
            shape_cache_next: 0,
            last_shape_idx: 0,
            elem_scratch: Vec::new(),
            prop_scratch: Vec::new(),
            val_scratch: Vec::new(),
        }
    }

    /// Reads the whole text and answers the value it describes.
    pub(super) fn read(&mut self, context: &mut Context) -> JsResult<JsValue> {
        self.read_nodes(context).map(|(value, _)| value)
    }

    /// Reads the whole text and answers the value it describes, with the tree of what each part
    /// of it was read from.
    pub(super) fn read_with_nodes(
        &mut self,
        context: &mut Context,
    ) -> JsResult<(JsValue, JsonNode)> {
        self.keep_nodes = true;
        let (value, node) = self.read_nodes(context)?;
        Ok((value, node.expect("the tree is kept when it is asked for")))
    }

    fn read_nodes(&mut self, context: &mut Context) -> JsResult<(JsValue, Option<JsonNode>)> {
        let mut stack: Vec<Container> = Vec::new();

        loop {
            self.skip_whitespace();

            let start = self.pos;
            let mut node = None;
            let mut value = match self.peek() {
                Some(unit) if unit == u16::from(b'{') => {
                    self.pos += 1;
                    if self.peek_after_whitespace() == Some(u16::from(b'}')) {
                        self.pos += 1;
                        node = self
                            .keep_nodes
                            .then(|| JsonNode::Object(FxHashMap::default()));
                        ParsedVal::Js(Self::new_empty_ordinary_object(context).into())
                    } else if !self.keep_nodes
                        && let Some(bytes) = self.input.as_latin1()
                        && let Some(entry) = self.shape_cache.get_mut(self.last_shape_idx)
                        && let Some(first_pat) = entry.raw_key_colons.first()
                        && bytes
                            .get(self.pos..)
                            .is_some_and(|rest| rest.starts_with(first_pat))
                    {
                        self.pos += first_pat.len();
                        entry.active_refs += 1;
                        stack.push(Container::FastObject {
                            base: self.val_scratch.len(),
                            cache_idx: self.last_shape_idx,
                            next_field: 1,
                        });
                        continue;
                    } else {
                        let key = self.read_key()?;
                        stack.push(Container::Object {
                            base: self.prop_scratch.len(),
                            key: Some(key),
                            nodes: FxHashMap::default(),
                        });
                        continue;
                    }
                }
                Some(unit) if unit == u16::from(b'[') => {
                    self.pos += 1;
                    if self.peek_after_whitespace() == Some(u16::from(b']')) {
                        self.pos += 1;
                        node = self.keep_nodes.then(|| JsonNode::Array(Vec::new()));
                        ParsedVal::Js(Array::create_array_from_list(Vec::new(), context).into())
                    } else {
                        stack.push(Container::Array {
                            base: self.elem_scratch.len(),
                            nodes: Vec::new(),
                        });
                        continue;
                    }
                }
                Some(unit) if unit == u16::from(b'"') => self.read_value_string()?,
                Some(unit) if unit == u16::from(b't') => {
                    self.read_literal(b"true")?;
                    ParsedVal::Js(true.into())
                }
                Some(unit) if unit == u16::from(b'f') => {
                    self.read_literal(b"false")?;
                    ParsedVal::Js(false.into())
                }
                Some(unit) if unit == u16::from(b'n') => {
                    self.read_literal(b"null")?;
                    ParsedVal::Js(JsValue::null())
                }
                Some(unit) if unit == u16::from(b'-') || is_digit(unit) => {
                    ParsedVal::Js(self.read_number()?)
                }
                Some(_) => return Err(self.unexpected_token()),
                None => return Err(Self::end_of_input()),
            };
            // Whatever is not a container is a primitive, read from `start` to here.
            if self.keep_nodes && node.is_none() {
                let js_val = value.into_js_value();
                node = Some(JsonNode::Primitive {
                    source: self.input.slice(start, self.pos).into(),
                    value: js_val.clone(),
                });
                value = ParsedVal::Js(js_val);
            }

            // The value is complete: give it to the container it belongs to, and close every
            // container it completes.
            loop {
                let Some(container) = stack.last_mut() else {
                    self.skip_whitespace();
                    if self.pos != self.input.len() {
                        return Err(self.at("Unexpected non-whitespace character after JSON"));
                    }
                    return Ok((value.into_js_value(), node));
                };

                match container {
                    Container::Array { nodes, .. } => {
                        self.elem_scratch.push(value);
                        nodes.extend(node.take());
                    }
                    Container::Object { key, nodes, .. } => {
                        let key = key.take().expect("a member's key is read before its value");
                        if let Some(node) = node.take() {
                            nodes.insert(key.clone(), node);
                        }
                        self.prop_scratch.push((key, value));
                    }
                    Container::FastObject { .. } => {
                        self.val_scratch.push(value);
                    }
                }

                let is_array = matches!(stack.last(), Some(Container::Array { .. }));
                let separator = if is_array {
                    "Expected ',' or ']' after array element in JSON"
                } else {
                    "Expected ',' or '}' after property value in JSON"
                };

                self.skip_whitespace();
                match self.peek() {
                    Some(unit) if unit == u16::from(b',') => {
                        self.pos += 1;
                        if let Some(Container::FastObject {
                            base,
                            cache_idx,
                            next_field,
                        }) = stack.last_mut()
                        {
                            let (base, cache_idx, nf) = (*base, *cache_idx, *next_field);
                            self.skip_whitespace();
                            if let Some(bytes) = self.input.as_latin1()
                                && let Some(pat) =
                                    self.shape_cache[cache_idx].raw_key_colons.get(nf)
                                && bytes
                                    .get(self.pos..)
                                    .is_some_and(|rest| rest.starts_with(pat))
                            {
                                self.pos += pat.len();
                                if let Some(Container::FastObject { next_field, .. }) =
                                    stack.last_mut()
                                {
                                    *next_field = nf + 1;
                                }
                                break;
                            }
                            // Demote seamlessly to general `Container::Object` on any prefix mismatch.
                            let prop_base = self.prop_scratch.len();
                            let entry = &mut self.shape_cache[cache_idx];
                            entry.active_refs -= 1;
                            let keys = &entry.keys;
                            for (i, v) in self.val_scratch.drain(base..).enumerate() {
                                self.prop_scratch.push((keys[i].clone(), v));
                            }
                            let next_key = self.read_key()?;
                            *stack.last_mut().expect("FastObject is on stack") =
                                Container::Object {
                                    base: prop_base,
                                    key: Some(next_key),
                                    nodes: FxHashMap::default(),
                                };
                            break;
                        }
                        if let Some(Container::Object { key, .. }) = stack.last_mut() {
                            self.skip_whitespace();
                            *key = Some(self.read_key()?);
                        }
                        break;
                    }
                    Some(unit) if unit == u16::from(b']') && is_array => {
                        self.pos += 1;
                        let Some(Container::Array { base, nodes }) = stack.pop() else {
                            unreachable!("an array closes only an array")
                        };
                        node = self.keep_nodes.then_some(JsonNode::Array(nodes));
                        value = ParsedVal::Js(self.build_array_from_scratch(base, context).into());
                    }
                    Some(unit) if unit == u16::from(b'}') && !is_array => {
                        self.pos += 1;
                        match stack.pop() {
                            Some(Container::Object { base, nodes, .. }) => {
                                node = self.keep_nodes.then_some(JsonNode::Object(nodes));
                                value = ParsedVal::Js(
                                    self.build_object_from_scratch(base, context)?.into(),
                                );
                            }
                            Some(Container::FastObject {
                                base,
                                cache_idx,
                                next_field,
                            }) => {
                                node = None;
                                value = ParsedVal::Js(
                                    self.finish_fast_object(base, cache_idx, next_field, context)?
                                        .into(),
                                );
                            }
                            _ => unreachable!("an object closes only an object"),
                        }
                    }
                    _ => return Err(self.at(separator)),
                }
            }
        }
    }

    fn build_array_from_scratch(&mut self, base: usize, context: &mut Context) -> JsObject {
        let len_usize = self.elem_scratch.len() - base;
        if len_usize == 0 {
            return Array::create_array_from_list(Vec::new(), context);
        }
        let has_short = self.elem_scratch[base..]
            .iter()
            .any(|v| matches!(v, ParsedVal::ShortLatin1(_)));
        if !has_short {
            return Array::create_array_from_list(
                self.elem_scratch
                    .drain(base..)
                    .map(ParsedVal::into_js_value),
                context,
            );
        }
        let len = u32::try_from(len_usize).expect("JSON array length fits in u32");
        let elems = Elements::alloc_in(len, &mut context.heap);
        let elem_root = TempRoot::new(elems.cell_ptr());
        for (i, val) in self.elem_scratch.drain(base..).enumerate() {
            let traced = val.into_traced_in(&mut context.heap);
            #[allow(clippy::cast_possible_truncation)]
            Elements::from_cell(elem_root.cell_ptr()).set_raw(i as u32, traced);
        }
        let live_elems = Elements::from_cell(elem_root.cell_ptr());
        context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .array()
            .create_array_in(
                len,
                Some(live_elems),
                ElementsKind::PackedAny,
                &mut context.heap,
            )
    }

    #[inline]
    fn finish_fast_object(
        &mut self,
        base: usize,
        cache_idx: usize,
        next_field: usize,
        context: &mut Context,
    ) -> JsResult<JsObject> {
        let entry = &mut self.shape_cache[cache_idx];
        entry.active_refs -= 1;
        if next_field == entry.keys.len() {
            let shape_ptr = entry.shape.cell_ptr();
            // SAFETY: `entry.shape` is a rooted `Shape` handle holding a live `ShapeCell`.
            let cap = usize::from(
                unsafe { ShapeCell::from_cell(shape_ptr) }
                    .inobject_capacity
                    .get(),
            );
            if cap >= next_field {
                let has_deferred = self.val_scratch[base..]
                    .iter()
                    .any(|v| matches!(v, ParsedVal::ShortLatin1(_)));
                let cell = alloc_ordinary_cell_in(shape_ptr, ObjectFlags::EMPTY, &mut context.heap);
                if !has_deferred {
                    for (i, val) in self.val_scratch.drain(base..).enumerate() {
                        cell_set_inobject(cell, i, TracedValue::from_js_value(val.into_js_value()));
                    }
                    return Ok(cell_to_js_object::<OrdinaryObject>(cell).upcast());
                }
                let obj_root = TempRoot::new(cell);
                for (i, val) in self.val_scratch.drain(base..).enumerate() {
                    let traced = val.into_traced_in(&mut context.heap);
                    cell_set_inobject(obj_root.cell_ptr(), i, traced);
                }
                return Ok(cell_to_js_object::<OrdinaryObject>(obj_root.cell_ptr()).upcast());
            }
        }
        let prop_base = self.prop_scratch.len();
        let keys = &self.shape_cache[cache_idx].keys;
        for (i, v) in self.val_scratch.drain(base..).enumerate() {
            self.prop_scratch.push((keys[i].clone(), v));
        }
        self.build_object_from_scratch(prop_base, context)
    }

    #[inline]
    fn new_empty_ordinary_object(context: &mut Context) -> JsObject {
        context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .ordinary_object()
            .create_in(OrdinaryObject, Vec::default(), &mut context.heap)
    }

    /// Materializes a JSON object onto a shared [`ShapeCell`] with direct in-object slot writes
    /// when all keys are distinct non-index strings within the fast-object property limit, falling
    /// back to standard `CreateDataProperty` on a shared-shape empty object otherwise.
    fn build_object_from_scratch(
        &mut self,
        base: usize,
        context: &mut Context,
    ) -> JsResult<JsObject> {
        let len = self.prop_scratch.len() - base;
        if len == 0 {
            return Ok(Self::new_empty_ordinary_object(context));
        }

        if len <= MAX_FAST_OBJECT_PROPS {
            if let Some(shape_ptr) = self.lookup_cached_shape(base) {
                return Ok(self.alloc_fast_object_from_scratch(shape_ptr, base, context));
            }
            if let Some(shape_ptr) = self.try_build_shared_shape(base, context) {
                return Ok(self.alloc_fast_object_from_scratch(shape_ptr, base, context));
            }
        }

        let object = Self::new_empty_ordinary_object(context);
        for (key, val) in self.prop_scratch.drain(base..) {
            object.create_data_property(key, val.into_js_value(), context)?;
        }
        Ok(object)
    }

    fn lookup_cached_shape(&mut self, base: usize) -> Option<boa_heap::CellPtr> {
        let props = &self.prop_scratch[base..];
        let len = props.len();
        for (idx, entry) in self.shape_cache.iter().enumerate() {
            if entry.keys.len() == len
                && entry
                    .keys
                    .iter()
                    .zip(props.iter())
                    .all(|(cached, (key, _))| cached == key)
            {
                let ptr = entry.shape.cell_ptr();
                // SAFETY: `entry.shape` is a rooted `Shape` handle holding a live `ShapeCell`.
                let cap = usize::from(unsafe { ShapeCell::from_cell(ptr) }.inobject_capacity.get());
                if cap >= len {
                    self.last_shape_idx = idx;
                    return Some(ptr);
                }
            }
        }
        None
    }

    fn try_build_shared_shape(
        &mut self,
        base: usize,
        context: &mut Context,
    ) -> Option<boa_heap::CellPtr> {
        let props = &self.prop_scratch[base..];
        let len = props.len();
        let cap = u16::try_from(len).ok()?;

        // Reject array-index keys (e.g. `"0"`) and, for small objects, quickly reject duplicates
        // before touching the shared shape transition tree.
        for (i, (key, _)) in props.iter().enumerate() {
            if !matches!(PropertyKey::from(key.clone()), PropertyKey::String(_)) {
                return None;
            }
            if len <= 8 && props[..i].iter().any(|(prev, _)| prev == key) {
                return None;
            }
        }

        let mut shape = context
            .vm
            .realm()
            .ordinary_literal_root(cap, &mut context.heap);
        for (key, _) in props {
            let prop_key = PropertyKey::String(key.clone());
            // SAFETY: `shape` is a live shared `ShapeCell` under no-GC.
            let sc = unsafe { ShapeCell::from_cell(shape) };
            if sc.is_exclusive()
                || sc.lookup(&prop_key).is_some()
                || sc.exceeds_branch_limit(true, &prop_key, JSON_PROP_ATTRS)
            {
                return None;
            }
            shape = ShapeCell::transition_add_property_in(
                shape,
                prop_key,
                JSON_PROP_ATTRS,
                &mut context.heap,
            );
        }

        // SAFETY: `shape` is the live resulting `ShapeCell`.
        let final_cap = usize::from(
            unsafe { ShapeCell::from_cell(shape) }
                .inobject_capacity
                .get(),
        );
        if final_cap < len {
            return None;
        }

        let keys: Vec<JsString> = props.iter().map(|(k, _)| k.clone()).collect();
        let mut raw_key_colons = Vec::with_capacity(keys.len());
        let mut all_simple_latin1 = true;
        for k in &keys {
            if let JsStrVariant::Latin1(kb) = k.as_str().variant()
                && kb.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\')
            {
                let mut pat = Vec::with_capacity(kb.len() + 3);
                pat.push(b'"');
                pat.extend_from_slice(kb);
                pat.push(b'"');
                pat.push(b':');
                raw_key_colons.push(pat.into_boxed_slice());
            } else {
                all_simple_latin1 = false;
                break;
            }
        }
        if !all_simple_latin1 {
            raw_key_colons.clear();
        }

        let entry = ShapeCacheEntry {
            keys,
            raw_key_colons,
            shape: Shape::from_cell_ptr(shape),
            active_refs: 0,
        };
        if self.shape_cache.len() < MAX_SHAPE_CACHE {
            let idx = self.shape_cache.len();
            self.shape_cache.push(entry);
            self.last_shape_idx = idx;
        } else if let Some(idx) = (0..MAX_SHAPE_CACHE)
            .map(|offset| (self.shape_cache_next + offset) % MAX_SHAPE_CACHE)
            .find(|&slot| self.shape_cache[slot].active_refs == 0)
        {
            self.shape_cache[idx] = entry;
            self.shape_cache_next = (idx + 1) % MAX_SHAPE_CACHE;
            self.last_shape_idx = idx;
        }
        Some(shape)
    }

    #[inline]
    fn alloc_fast_object_from_scratch(
        &mut self,
        shape: boa_heap::CellPtr,
        base: usize,
        context: &mut Context,
    ) -> JsObject {
        let has_deferred_strings = self.prop_scratch[base..]
            .iter()
            .any(|(_, val)| matches!(val, ParsedVal::ShortLatin1(_)));
        let cell = alloc_ordinary_cell_in(shape, ObjectFlags::EMPTY, &mut context.heap);
        if !has_deferred_strings {
            for (i, (_, val)) in self.prop_scratch.drain(base..).enumerate() {
                cell_set_inobject(cell, i, TracedValue::from_js_value(val.into_js_value()));
            }
            return cell_to_js_object::<OrdinaryObject>(cell).upcast();
        }
        let obj_root = TempRoot::new(cell);
        for (i, (_, val)) in self.prop_scratch.drain(base..).enumerate() {
            let traced = val.into_traced_in(&mut context.heap);
            cell_set_inobject(obj_root.cell_ptr(), i, traced);
        }
        cell_to_js_object::<OrdinaryObject>(obj_root.cell_ptr()).upcast()
    }

    /// Reads a member's key and the colon after it.
    fn read_key(&mut self) -> JsResult<JsString> {
        self.skip_whitespace();

        if let Some(bytes) = self.input.as_latin1() {
            if bytes.get(self.pos).copied() != Some(b'"') {
                return Err(self.at("Expected double-quoted property name in JSON"));
            }
            let key = self.read_latin1_string_cached(bytes)?;
            self.skip_whitespace_latin1(bytes);
            if bytes.get(self.pos).copied() != Some(b':') {
                return Err(self.at("Expected ':' after property name in JSON"));
            }
            self.pos += 1;
            return Ok(key);
        }

        if self.peek() != Some(u16::from(b'"')) {
            return Err(self.at("Expected double-quoted property name in JSON"));
        }
        let key = self.read_string()?;

        self.skip_whitespace();
        if self.peek() != Some(u16::from(b':')) {
            return Err(self.at("Expected ':' after property name in JSON"));
        }
        self.pos += 1;

        Ok(key)
    }

    /// Fast path for reading an object property key from a Latin-1 JSON input, caching repeated
    /// unescaped keys to avoid allocating fresh `JsString`s for homogeneous JSON objects.
    fn read_latin1_string_cached(&mut self, bytes: &'a [u8]) -> JsResult<JsString> {
        self.pos += 1;
        let start = self.pos;
        let len = bytes.len();

        while self.pos < len {
            let b = bytes[self.pos];
            if b == b'"' {
                let slice = &bytes[start..self.pos];
                self.pos += 1;
                if slice.len() <= MAX_CACHED_KEY_LEN {
                    if let Some(cached) = self.key_cache.get(slice) {
                        return Ok(cached.clone());
                    }
                    let s = JsString::from(JsStr::latin1(slice));
                    if self.key_cache.len() < MAX_KEY_CACHE {
                        self.key_cache.insert(slice, s.clone());
                    }
                    return Ok(s);
                }
                return Ok(JsStr::latin1(slice).into());
            }
            if b == b'\\' {
                return self.finish_escaped_latin1_string(bytes, start);
            }
            if b < 0x20 {
                return Err(self.at("Bad control character in string literal in JSON"));
            }
            self.pos += 1;
        }

        Err(self.at("Unterminated string in JSON"))
    }

    /// Reads a JSON string value, deferring unescaped short Latin-1 slices on the non-reviver fast
    /// path so they materialize directly into zero-finalizer nursery `StringCell`s.
    #[inline]
    fn read_value_string(&mut self) -> JsResult<ParsedVal<'a>> {
        if !self.keep_nodes
            && let Some(bytes) = self.input.as_latin1()
        {
            self.pos += 1;
            let start = self.pos;
            let len = bytes.len();
            self.pos = scan_plain_json_latin1_swar(bytes, self.pos);

            while self.pos < len {
                let b = bytes[self.pos];
                if b == b'"' {
                    let slice = &bytes[start..self.pos];
                    self.pos += 1;
                    return Ok(match slice.len() {
                        0 => ParsedVal::Js(StaticJsStrings::EMPTY_STRING.into()),
                        1 => ParsedVal::Js(StaticJsStrings::latin1_char(slice[0]).into()),
                        n if n <= MAX_HEAP_STRING_BYTES => ParsedVal::ShortLatin1(slice),
                        _ => ParsedVal::Js(JsString::from(JsStr::latin1(slice)).into()),
                    });
                }
                if b == b'\\' {
                    return Ok(ParsedVal::Js(
                        self.finish_escaped_latin1_string(bytes, start)?.into(),
                    ));
                }
                if b < 0x20 {
                    return Err(self.at("Bad control character in string literal in JSON"));
                }
                self.pos += 1;
            }

            return Err(self.at("Unterminated string in JSON"));
        }
        Ok(ParsedVal::Js(self.read_string()?.into()))
    }

    fn read_string(&mut self) -> JsResult<JsString> {
        if let Some(bytes) = self.input.as_latin1() {
            return self.read_latin1_string(bytes);
        }

        self.pos += 1;
        let start = self.pos;

        while let Some(unit) = self.peek() {
            match unit {
                unit if unit == u16::from(b'"') => {
                    let end = self.pos;
                    self.pos += 1;
                    return Ok(self.input.slice(start, end).into());
                }
                unit if unit == u16::from(b'\\') => break,
                unit if unit < 0x20 => {
                    return Err(self.at("Bad control character in string literal in JSON"));
                }
                _ => self.pos += 1,
            }
        }

        // The string has an escape in it, so its code units are collected as they are read.
        let mut units = self.input.units(start, self.pos);
        loop {
            let Some(unit) = self.peek() else {
                return Err(self.at("Unterminated string in JSON"));
            };
            match unit {
                unit if unit == u16::from(b'"') => {
                    self.pos += 1;
                    return Ok(JsString::from(&units[..]));
                }
                unit if unit == u16::from(b'\\') => {
                    self.pos += 1;
                    units.push(self.read_escape()?);
                }
                unit if unit < 0x20 => {
                    return Err(self.at("Bad control character in string literal in JSON"));
                }
                _ => {
                    units.push(unit);
                    self.pos += 1;
                }
            }
        }
    }

    #[inline]
    fn read_latin1_string(&mut self, bytes: &'a [u8]) -> JsResult<JsString> {
        self.pos += 1;
        let start = self.pos;
        let len = bytes.len();
        self.pos = scan_plain_json_latin1_swar(bytes, self.pos);

        while self.pos < len {
            let b = bytes[self.pos];
            if b == b'"' {
                let end = self.pos;
                self.pos += 1;
                return Ok(JsStr::latin1(&bytes[start..end]).into());
            }
            if b == b'\\' {
                return self.finish_escaped_latin1_string(bytes, start);
            }
            if b < 0x20 {
                return Err(self.at("Bad control character in string literal in JSON"));
            }
            self.pos += 1;
        }

        Err(self.at("Unterminated string in JSON"))
    }

    /// Finishes reading a Latin-1 JSON string starting at `start` when a backslash has been
    /// encountered at `self.pos`. Keeps output Latin-1 unless a `\uXXXX` escape produces `> 0xFF`.
    fn finish_escaped_latin1_string(
        &mut self,
        bytes: &'a [u8],
        start: usize,
    ) -> JsResult<JsString> {
        let len = bytes.len();
        let mut latin1 = Vec::with_capacity((self.pos - start) + 16);
        latin1.extend_from_slice(&bytes[start..self.pos]);
        let mut utf16: Option<Vec<u16>> = None;

        loop {
            if self.pos >= len {
                return Err(self.at("Unterminated string in JSON"));
            }
            let b = bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(match utf16 {
                    Some(units) => JsString::from(&units[..]),
                    None => JsStr::latin1(&latin1).into(),
                });
            }
            if b == b'\\' {
                self.pos += 1;
                let escaped = self.read_escape()?;
                if let Some(ref mut units) = utf16 {
                    units.push(escaped);
                } else if let Ok(byte) = u8::try_from(escaped) {
                    latin1.push(byte);
                } else {
                    let mut units: Vec<u16> = latin1.iter().copied().map(u16::from).collect();
                    units.push(escaped);
                    utf16 = Some(units);
                }
            } else if b < 0x20 {
                return Err(self.at("Bad control character in string literal in JSON"));
            } else {
                self.pos += 1;
                if let Some(ref mut units) = utf16 {
                    units.push(u16::from(b));
                } else {
                    latin1.push(b);
                }
            }
        }
    }

    /// Reads the escape whose backslash has just been consumed, and answers the code unit it
    /// stands for.
    fn read_escape(&mut self) -> JsResult<u16> {
        let Some(unit) = self.peek() else {
            return Err(self.at("Unterminated string in JSON"));
        };
        self.pos += 1;

        Ok(match unit {
            unit if unit == u16::from(b'"') => u16::from(b'"'),
            unit if unit == u16::from(b'\\') => u16::from(b'\\'),
            unit if unit == u16::from(b'/') => u16::from(b'/'),
            unit if unit == u16::from(b'b') => 0x08,
            unit if unit == u16::from(b'f') => 0x0C,
            unit if unit == u16::from(b'n') => u16::from(b'\n'),
            unit if unit == u16::from(b'r') => u16::from(b'\r'),
            unit if unit == u16::from(b't') => u16::from(b'\t'),
            unit if unit == u16::from(b'u') => self.read_hex4()?,
            _ => {
                return Err(self
                    .error_at(self.pos - 1, "Bad escaped character in JSON")
                    .into());
            }
        })
    }

    fn read_hex4(&mut self) -> JsResult<u16> {
        let mut unit = 0;

        for _ in 0..4 {
            let Some(digit) = self.peek().and_then(hex_value) else {
                return Err(self.at("Bad Unicode escape in JSON"));
            };
            unit = (unit << 4) | u16::from(digit);
            self.pos += 1;
        }

        Ok(unit)
    }

    fn read_number(&mut self) -> JsResult<JsValue> {
        if let Some(bytes) = self.input.as_latin1() {
            return self.read_latin1_number(bytes);
        }

        let start = self.pos;
        let mut is_float = false;

        if self.peek() == Some(u16::from(b'-')) {
            self.pos += 1;
            if !self.peek().is_some_and(is_digit) {
                return Err(self.at("No number after minus sign in JSON"));
            }
        }

        match self.peek() {
            Some(unit) if unit == u16::from(b'0') => {
                self.pos += 1;
                if self.peek().is_some_and(is_digit) {
                    return Err(self.at("Unexpected number in JSON"));
                }
            }
            Some(unit) if is_digit(unit) => self.skip_digits(),
            _ => return Err(self.unexpected_token()),
        }

        if self.peek() == Some(u16::from(b'.')) {
            is_float = true;
            self.pos += 1;
            if !self.peek().is_some_and(is_digit) {
                return Err(self.at("Unterminated fractional number in JSON"));
            }
            self.skip_digits();
        }

        if matches!(self.peek(), Some(unit) if unit == u16::from(b'e') || unit == u16::from(b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(unit) if unit == u16::from(b'+') || unit == u16::from(b'-'))
            {
                self.pos += 1;
            }
            if !self.peek().is_some_and(is_digit) {
                return Err(self.at("Exponent part is missing a number in JSON"));
            }
            self.skip_digits();
        }

        let len = self.pos - start;
        let mut stack_buf = [0u8; 64];
        if len <= stack_buf.len() {
            for (dst, idx) in stack_buf[..len].iter_mut().zip(start..self.pos) {
                *dst = u8::try_from(self.input.at(idx)).expect("the number grammar is ASCII");
            }
            return Ok(parse_ascii_number(&stack_buf[..len], is_float));
        }

        let digits: Vec<u8> = (start..self.pos)
            .map(|idx| u8::try_from(self.input.at(idx)).expect("the number grammar is ASCII"))
            .collect();
        Ok(parse_ascii_number(&digits, is_float))
    }

    #[inline]
    fn read_latin1_number(&mut self, bytes: &'a [u8]) -> JsResult<JsValue> {
        let start = self.pos;
        let len = bytes.len();
        let mut is_neg = false;
        let mut is_float = false;

        if self.pos < len && bytes[self.pos] == b'-' {
            is_neg = true;
            self.pos += 1;
            if self.pos >= len || !bytes[self.pos].is_ascii_digit() {
                return Err(self.at("No number after minus sign in JSON"));
            }
        }

        let mut acc: u64 = 0;
        let mut int_digits: usize = 0;
        if self.pos < len && bytes[self.pos] == b'0' {
            self.pos += 1;
            int_digits = 1;
            if self.pos < len && bytes[self.pos].is_ascii_digit() {
                return Err(self.at("Unexpected number in JSON"));
            }
        } else if self.pos < len && bytes[self.pos].is_ascii_digit() {
            while self.pos < len {
                let b = bytes[self.pos];
                if !b.is_ascii_digit() {
                    break;
                }
                if int_digits < 11 {
                    acc = acc * 10 + u64::from(b - b'0');
                    int_digits += 1;
                }
                self.pos += 1;
            }
        } else {
            return Err(self.unexpected_token());
        }

        if self.pos < len && bytes[self.pos] == b'.' {
            is_float = true;
            self.pos += 1;
            if self.pos >= len || !bytes[self.pos].is_ascii_digit() {
                return Err(self.at("Unterminated fractional number in JSON"));
            }
            while self.pos < len && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }

        if self.pos < len && (bytes[self.pos] == b'e' || bytes[self.pos] == b'E') {
            is_float = true;
            self.pos += 1;
            if self.pos < len && (bytes[self.pos] == b'+' || bytes[self.pos] == b'-') {
                self.pos += 1;
            }
            if self.pos >= len || !bytes[self.pos].is_ascii_digit() {
                return Err(self.at("Exponent part is missing a number in JSON"));
            }
            while self.pos < len && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }

        if !is_float && int_digits <= 10 {
            if !is_neg {
                if let Ok(i) = i32::try_from(acc) {
                    return Ok(JsValue::from(i));
                }
            } else if acc == 0 {
                return Ok(JsValue::from(-0.0_f64));
            } else if let Ok(i) = i32::try_from(-i64::try_from(acc).expect("10 digits fit in i64"))
            {
                return Ok(JsValue::from(i));
            }
        }

        Ok(parse_ascii_float(&bytes[start..self.pos]))
    }

    fn read_literal(&mut self, literal: &[u8]) -> JsResult<()> {
        if let Some(bytes) = self.input.as_latin1()
            && bytes.get(self.pos..self.pos + literal.len()) == Some(literal)
        {
            self.pos += literal.len();
            return Ok(());
        }

        for expected in literal {
            match self.peek() {
                Some(unit) if unit == u16::from(*expected) => self.pos += 1,
                Some(_) => return Err(self.unexpected_token()),
                None => return Err(Self::end_of_input()),
            }
        }

        Ok(())
    }

    fn skip_digits(&mut self) {
        while self.peek().is_some_and(is_digit) {
            self.pos += 1;
        }
    }

    #[inline]
    fn skip_whitespace_latin1(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        while self.pos < len {
            match bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    #[inline]
    fn skip_whitespace(&mut self) {
        if let Some(bytes) = self.input.as_latin1() {
            self.skip_whitespace_latin1(bytes);
            return;
        }
        while self.peek().is_some_and(is_whitespace) {
            self.pos += 1;
        }
    }

    fn peek_after_whitespace(&mut self) -> Option<u16> {
        self.skip_whitespace();
        self.peek()
    }

    #[inline]
    fn peek(&self) -> Option<u16> {
        (self.pos < self.input.len()).then(|| self.input.at(self.pos))
    }

    fn at(&self, message: &str) -> JsError {
        self.error_at(self.pos, message).into()
    }

    /// The error for a text that ends where a value was expected, which names no position.
    fn end_of_input() -> JsError {
        JsNativeError::syntax()
            .with_message("Unexpected end of JSON input")
            .into()
    }

    /// A syntax error whose message names `position` and the line and column it falls on.
    fn error_at(&self, position: usize, message: &str) -> JsNativeError {
        let (line, column) = self.line_column(position);
        JsNativeError::syntax().with_message(format!(
            "{message} at position {position} (line {line} column {column})"
        ))
    }

    /// The error for a code unit no value starts with.
    fn unexpected_token(&self) -> JsError {
        let Some(unit) = self.peek() else {
            return Self::end_of_input();
        };

        // Node answers a text that is one of the names JSON has no value for by quoting it alone.
        let tail = String::from_utf16_lossy(&self.input.units(self.pos, self.input.len()));
        if matches!(tail.as_str(), "undefined" | "NaN" | "Infinity") {
            return JsNativeError::syntax()
                .with_message(format!("\"{tail}\" is not valid JSON"))
                .into();
        }

        JsNativeError::syntax()
            .with_message(format!(
                "Unexpected token '{}', {} is not valid JSON",
                char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER),
                self.excerpt()
            ))
            .into()
    }

    /// The text an `Unexpected token` message quotes: the whole text when it is short, and the
    /// code units around the token when it is not.
    fn excerpt(&self) -> String {
        let len = self.input.len();
        let text = |start: usize, end: usize| {
            format!(
                "{:?}",
                String::from_utf16_lossy(&self.input.units(start, end))
            )
        };

        if len <= QUOTE_WHOLE {
            text(0, len)
        } else if self.pos < QUOTE_BEFORE {
            format!("{}...", text(0, QUOTE_BEFORE))
        } else {
            format!("...{}", text(self.pos - QUOTE_BEFORE, self.pos + 1))
        }
    }

    fn line_column(&self, position: usize) -> (usize, usize) {
        let mut line = 1;
        let mut column = 1;

        for index in 0..position {
            if self.input.at(index) == u16::from(b'\n') {
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
        }

        (line, column)
    }
}

/// Parses a validated JSON ASCII number slice into an `i32` (matching script literals, except
/// `-0` which remains `-0.0`) or `f64` without heap allocation.
#[inline]
fn parse_ascii_number(bytes: &[u8], is_float: bool) -> JsValue {
    if !is_float && bytes != b"-0" && bytes.len() <= 11 {
        let (neg, digits) = match bytes.first() {
            Some(b'-') => (true, &bytes[1..]),
            _ => (false, bytes),
        };
        if digits.len() <= 10 {
            let mut acc: u64 = 0;
            for &b in digits {
                acc = acc * 10 + u64::from(b - b'0');
            }
            if !neg {
                if let Ok(i) = i32::try_from(acc) {
                    return JsValue::from(i);
                }
            } else if let Ok(i) = i32::try_from(-i64::try_from(acc).expect("10 digits fit in i64"))
            {
                return JsValue::from(i);
            }
        }
    }
    parse_ascii_float(bytes)
}

#[inline]
fn parse_ascii_float(bytes: &[u8]) -> JsValue {
    let f = fast_float2::parse::<f64, _>(bytes).unwrap_or_else(|_| {
        std::str::from_utf8(bytes)
            .expect("the number grammar is ASCII")
            .parse::<f64>()
            .expect("the number grammar is a valid float")
    });
    JsValue::from(f)
}

/// Advances `pos` across 8-byte pure printable ASCII spans containing no `"`, `\`, or `< 0x20`.
#[inline]
fn scan_plain_json_latin1_swar(bytes: &[u8], mut pos: usize) -> usize {
    const HI_MASK: u64 = 0x8080_8080_8080_8080;
    const LO_ONES: u64 = 0x0101_0101_0101_0101;
    const SPACE_SPLAT: u64 = 0x2020_2020_2020_2020;
    const QUOTE_SPLAT: u64 = 0x2222_2222_2222_2222;
    const SLASH_SPLAT: u64 = 0x5C5C_5C5C_5C5C_5C5C;

    let len = bytes.len();
    while pos + 8 <= len {
        let chunk: [u8; 8] = bytes[pos..pos + 8].try_into().expect("8-byte slice");
        let w = u64::from_ne_bytes(chunk);
        // Stop on any non-ASCII byte (`>= 0x80`), control byte (`< 0x20`), `"` or `\`.
        let has_non_ascii = w & HI_MASK;
        let has_ctrl = w.wrapping_sub(SPACE_SPLAT) & !w & HI_MASK;
        let q = w ^ QUOTE_SPLAT;
        let has_quote = q.wrapping_sub(LO_ONES) & !q & HI_MASK;
        let s = w ^ SLASH_SPLAT;
        let has_slash = s.wrapping_sub(LO_ONES) & !s & HI_MASK;
        if (has_non_ascii | has_ctrl | has_quote | has_slash) != 0 {
            break;
        }
        pos += 8;
    }
    pos
}

#[inline]
fn is_digit(unit: u16) -> bool {
    (u16::from(b'0')..=u16::from(b'9')).contains(&unit)
}

#[inline]
fn is_whitespace(unit: u16) -> bool {
    unit == u16::from(b' ')
        || unit == u16::from(b'\t')
        || unit == u16::from(b'\n')
        || unit == u16::from(b'\r')
}

fn hex_value(unit: u16) -> Option<u8> {
    Some(match u8::try_from(unit).ok()? {
        digit @ b'0'..=b'9' => digit - b'0',
        digit @ b'a'..=b'f' => digit - b'a' + 10,
        digit @ b'A'..=b'F' => digit - b'A' + 10,
        _ => return None,
    })
}
