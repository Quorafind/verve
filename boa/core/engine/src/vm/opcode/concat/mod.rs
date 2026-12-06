use super::RegisterOperand;
use crate::builtins::number::format_i32_bytes;
use crate::heap::TracedValue;
use crate::object::string_cell::{MAX_HEAP_STRING_BYTES, alloc_traced_latin1_in, with_raw_js_str};
use crate::{Context, JsResult, JsString, vm::opcode::Operation};
use boa_heap::ValueTag;
use boa_string::JsStrVariant;
use thin_vec::ThinVec;

/// `ConcatToString` implements the Opcode Operation for `Opcode::ConcatToString`
///
/// Operation:
///  - Concat multiple stack objects into a string.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConcatToString;

impl ConcatToString {
    #[inline(always)]
    pub(super) fn operation(
        (string, values): (RegisterOperand, ThinVec<RegisterOperand>),
        context: &mut Context,
    ) -> JsResult<()> {
        if let Some(traced) = try_concat_fast(&values, context) {
            context.vm.set_register_raw(string.into(), traced);
            return Ok(());
        }
        let mut strings = Vec::with_capacity(values.len());
        for value in values {
            let val = context.vm.get_register(value.into()).clone();
            strings.push(val.to_string(context)?);
        }
        let s = JsString::concat_array(&strings.iter().map(JsString::as_str).collect::<Vec<_>>());
        context.vm.set_register(string.into(), s.into());
        Ok(())
    }
}

fn try_concat_fast(values: &[RegisterOperand], context: &mut Context) -> Option<TracedValue> {
    let mut stack_buf = [0u8; MAX_HEAP_STRING_BYTES];
    let mut written = 0usize;
    let mut ibuf = [0u8; 12];
    let mut rbuf = ryu_js::Buffer::new();
    for &reg in values {
        let raw = context.vm.get_register_slot(reg.into()).raw();
        match raw.tag() {
            ValueTag::String | ValueTag::HeapString => {
                // SAFETY: No GC runs while reading register slots into `stack_buf`.
                let ok = unsafe {
                    with_raw_js_str(raw, |s| {
                        let JsStrVariant::Latin1(b) = s.variant() else {
                            return false;
                        };
                        if written + b.len() > MAX_HEAP_STRING_BYTES {
                            return false;
                        }
                        stack_buf[written..written + b.len()].copy_from_slice(b);
                        written += b.len();
                        true
                    })
                    .unwrap_or(false)
                };
                if !ok {
                    return None;
                }
            }
            ValueTag::Int32 => {
                let b = format_i32_bytes(raw.as_i32()?, &mut ibuf);
                if written + b.len() > MAX_HEAP_STRING_BYTES {
                    return None;
                }
                stack_buf[written..written + b.len()].copy_from_slice(b);
                written += b.len();
            }
            ValueTag::Float64 => {
                let b = rbuf.format(raw.as_f64()?).as_bytes();
                if written + b.len() > MAX_HEAP_STRING_BYTES {
                    return None;
                }
                stack_buf[written..written + b.len()].copy_from_slice(b);
                written += b.len();
            }
            ValueTag::Bool => {
                let b: &[u8] = if raw.as_bool().unwrap_or(false) {
                    b"true"
                } else {
                    b"false"
                };
                if written + b.len() > MAX_HEAP_STRING_BYTES {
                    return None;
                }
                stack_buf[written..written + b.len()].copy_from_slice(b);
                written += b.len();
            }
            ValueTag::Null => {
                let b = b"null";
                if written + b.len() > MAX_HEAP_STRING_BYTES {
                    return None;
                }
                stack_buf[written..written + b.len()].copy_from_slice(b);
                written += b.len();
            }
            ValueTag::Undefined => {
                let b = b"undefined";
                if written + b.len() > MAX_HEAP_STRING_BYTES {
                    return None;
                }
                stack_buf[written..written + b.len()].copy_from_slice(b);
                written += b.len();
            }
            ValueTag::Object | ValueTag::Symbol | ValueTag::BigInt | ValueTag::Hole => {
                return None;
            }
        }
    }
    Some(alloc_traced_latin1_in(
        &stack_buf[..written],
        &mut context.heap,
    ))
}

impl Operation for ConcatToString {
    const NAME: &'static str = "ConcatToString";
    const INSTRUCTION: &'static str = "INST - ConcatToString";
    const COST: u8 = 6;
}
