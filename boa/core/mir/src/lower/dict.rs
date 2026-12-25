//! Inline Cranelift lowering for small-dictionary keyed property reads
//! (`RuntimeFn::GetKeyedGeneric` with `mode == 3`, e.g. `EventEmitter._events[type]`).

use boa_jit_abi::{
    HEAP_STRING_TAG, HOLE_BITS, InstanceType, JS_STRING_KIND_LATIN1_SEQ, JS_STRING_KIND_OFFSET,
    JS_STRING_KIND_STATIC, JS_STRING_LEN_OFFSET, JS_STRING_SEQ_DATA_OFFSET,
    JS_STRING_STATIC_LATIN1_PTR_OFFSET, NAME_DICT_BUCKET_CAP_OFFSET, NAME_DICT_ENTRY_ATTRS_OFFSET,
    NAME_DICT_ENTRY_KEY_OFFSET, NAME_DICT_ENTRY_SIZE, NAME_DICT_ENTRY_VALUE_OFFSET,
    NAME_DICT_HEADER_SIZE, NAME_DICT_LEN_OFFSET, NULL_BITS, OBJECT_SHAPE_OFFSET,
    OBJECT_SLOTS_OFFSET, OBJECT_TAG, RuntimeFn, SHAPE_FLAGS_OFFSET, SHAPE_INSTANCE_TYPE_OFFSET,
    SHAPE_PROTOTYPE_OFFSET, SLOT_ATTR_ACCESSOR_MASK, STRING_CELL_DATA_OFFSET,
    STRING_CELL_FLAG_UTF16, STRING_CELL_FLAGS_OFFSET, STRING_CELL_LEN_OFFSET, STRING_TAG,
    ShapeFlags, UNDEFINED_BITS,
};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I8, I16, I32, I64};
use cranelift_codegen::ir::{BlockArg, InstBuilder, Value};

use crate::index::FsId;

use super::{Lowerer, ValRes, jcx_offset};

/// Maximum `NameDictionaryHeader::len` scanned inline before falling back to the runtime helper.
const INLINE_DICT_MAX_LEN: i64 = 4;

impl Lowerer<'_, '_> {
    /// Inline fast path for `GetKeyedGeneric(obj, key, mode = 3)` on ordinary dictionary-mode
    /// objects with `len <= 4` and a `1..=8`-byte non-digit-prefixed Latin-1 string key
    /// (`HEAP_STRING_TAG` or flat `STRING_TAG`).
    ///
    /// - Hits directly return non-external-RC data values (`Object`, `HeapString`, primitives) with
    ///   zero C call or safepoint overhead.
    /// - Empty dictionaries and confirmed misses on `null`-prototype objects directly return
    ///   `undefined`.
    /// - Accessors, external-RC values (needing `pin_rc_return`), larger dictionaries, UTF-16/long
    ///   keys, digit-prefixed keys, and non-null-prototype misses fall back cleanly to
    ///   `RuntimeFn::GetKeyedGeneric`.
    #[allow(clippy::too_many_lines)]
    pub(super) fn lower_inline_dict_get(
        &mut self,
        obj: Value,
        key: Value,
        mode: Value,
        fs: FsId,
    ) -> ValRes {
        #[allow(clippy::cast_possible_truncation)]
        let obj_hi = i64::from((OBJECT_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let ext_hi = i64::from((STRING_TAG >> 48) as u16);

        let obj_shape_bb = self.b.create_block();
        let key_hs_bb = self.b.create_block();
        let key_ext_tag_bb = self.b.create_block();
        let key_ext_bb = self.b.create_block();
        let key_ext_seq_bb = self.b.create_block();
        let key_ext_static_bb = self.b.create_block();
        let key_ready_bb = self.b.create_block();
        let slots_chk_bb = self.b.create_block();
        let dict_hdr_bb = self.b.create_block();
        let dict_nonempty_bb = self.b.create_block();
        let entry_loop_bb = self.b.create_block();
        let entry_nonhole_bb = self.b.create_block();
        let entry_str_bb = self.b.create_block();
        let entry_static_bb = self.b.create_block();
        let entry_l1_bb = self.b.create_block();
        let entry_b0_bb = self.b.create_block();
        let entry_cmp_23_bb = self.b.create_block();
        let entry_cmp_48_bb = self.b.create_block();
        let entry_next_bb = self.b.create_block();
        let hit_bb = self.b.create_block();
        let hit_val_bb = self.b.create_block();
        let miss_proto_bb = self.b.create_block();
        let slow_bb = self.cold_block();
        let done_bb = self.b.create_block();

        self.b.append_block_param(key_ready_bb, I64); // k_data
        self.b.append_block_param(key_ready_bb, I32); // k_len
        self.b.append_block_param(entry_loop_bb, I64); // entry_ptr
        self.b.append_block_param(entry_loop_bb, I32); // rem
        self.b.append_block_param(entry_l1_bb, I64); // ek_data
        self.b.append_block_param(entry_l1_bb, I64); // ek_len
        self.b.append_block_param(hit_bb, I64); // matched entry_ptr
        self.b.append_block_param(done_bb, I64); // result

        // 1. Verify `obj` is an `InstanceType::Ordinary` object in dictionary mode.
        let obj_top = self.b.ins().ushr_imm_s(obj, 48);
        let is_obj = self.b.ins().icmp_imm_s(IntCC::Equal, obj_top, obj_hi);
        self.b.ins().brif(is_obj, obj_shape_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(obj_shape_bb);
        let obj_ptr = self.untag_pointer(obj);
        let shape_raw = self.load_t(I64, obj_ptr, jcx_offset(OBJECT_SHAPE_OFFSET));
        let shape_ptr = self.b.ins().band_imm_s(shape_raw, -8);
        let inst_ty = self.load_t(I8, shape_ptr, jcx_offset(SHAPE_INSTANCE_TYPE_OFFSET));
        let is_ord = self.b.ins().icmp_imm_s(
            IntCC::Equal,
            inst_ty,
            i64::from(InstanceType::Ordinary as u8),
        );
        let sflags = self.load_t(I32, shape_ptr, jcx_offset(SHAPE_FLAGS_OFFSET));
        let dict_bit = self
            .b
            .ins()
            .band_imm_s(sflags, i64::from(ShapeFlags::DICTIONARY.bits()));
        let is_dict = self.b.ins().icmp_imm_s(IntCC::NotEqual, dict_bit, 0);
        let obj_ok = self.b.ins().band(is_ord, is_dict);
        let key_top = self.b.ins().ushr_imm_s(key, 48);
        let key_is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, key_top, hs_hi);
        let go_hs = self.b.ins().band(obj_ok, key_is_hs);
        let check_ext_bb = self.b.create_block();
        self.b.ins().brif(go_hs, key_hs_bb, &[], check_ext_bb, &[]);

        self.b.switch_to_block(check_ext_bb);
        self.b.ins().brif(obj_ok, key_ext_tag_bb, &[], slow_bb, &[]);

        // 2. Decode `1..=8`-byte Latin-1 `key` into `(k_data, k_len)`.
        self.b.switch_to_block(key_hs_bb);
        let kh_ptr = self.untag_pointer(key);
        let kh_flags = self.load_t(I32, kh_ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let kh_utf16 = self
            .b
            .ins()
            .band_imm_s(kh_flags, i64::from(STRING_CELL_FLAG_UTF16));
        let kh_l1 = self.b.ins().icmp_imm_s(IntCC::Equal, kh_utf16, 0);
        let kh_len = self.load_t(I32, kh_ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
        let kh_m1 = self.b.ins().iadd_imm_s(kh_len, -1);
        let kh_short = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, kh_m1, 8);
        let kh_ok = self.b.ins().band(kh_l1, kh_short);
        let kh_data = self
            .b
            .ins()
            .iadd_imm_s(kh_ptr, i64::try_from(STRING_CELL_DATA_OFFSET).unwrap_or(16));
        self.b.ins().brif(
            kh_ok,
            key_ready_bb,
            &[BlockArg::Value(kh_data), BlockArg::Value(kh_len)],
            slow_bb,
            &[],
        );

        self.b.switch_to_block(key_ext_tag_bb);
        let key_is_ext = self.b.ins().icmp_imm_s(IntCC::Equal, key_top, ext_hi);
        self.b.ins().brif(key_is_ext, key_ext_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(key_ext_bb);
        let ke_ptr = self.untag_pointer(key);
        let ke_len64 = self.load_t(I64, ke_ptr, jcx_offset(JS_STRING_LEN_OFFSET));
        let ke_m1 = self.b.ins().iadd_imm_s(ke_len64, -1);
        let ke_short = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, ke_m1, 8);
        let ke_kind = self.load_t(I8, ke_ptr, jcx_offset(JS_STRING_KIND_OFFSET));
        let ke_is_seq =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, ke_kind, i64::from(JS_STRING_KIND_LATIN1_SEQ));
        let ke_seq_ok = self.b.ins().band(ke_short, ke_is_seq);
        let key_ext_chk_static_bb = self.b.create_block();
        self.b
            .ins()
            .brif(ke_seq_ok, key_ext_seq_bb, &[], key_ext_chk_static_bb, &[]);

        self.b.switch_to_block(key_ext_seq_bb);
        let ke_len = self.b.ins().ireduce(I32, ke_len64);
        let ke_data = self.b.ins().iadd_imm_s(
            ke_ptr,
            i64::try_from(JS_STRING_SEQ_DATA_OFFSET).unwrap_or(64),
        );
        self.b.ins().jump(
            key_ready_bb,
            &[BlockArg::Value(ke_data), BlockArg::Value(ke_len)],
        );

        self.b.switch_to_block(key_ext_chk_static_bb);
        let ke_is_static =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, ke_kind, i64::from(JS_STRING_KIND_STATIC));
        let ke_static_ok = self.b.ins().band(ke_short, ke_is_static);
        self.b
            .ins()
            .brif(ke_static_ok, key_ext_static_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(key_ext_static_bb);
        let ke_static_data =
            self.load_t(I64, ke_ptr, jcx_offset(JS_STRING_STATIC_LATIN1_PTR_OFFSET));
        let ke_static_nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, ke_static_data, 0);
        let ke_static_len = self.b.ins().ireduce(I32, ke_len64);
        self.b.ins().brif(
            ke_static_nz,
            key_ready_bb,
            &[
                BlockArg::Value(ke_static_data),
                BlockArg::Value(ke_static_len),
            ],
            slow_bb,
            &[],
        );

        // Reject ASCII digit-prefixed keys so array-index properties always go through `slow_bb`.
        self.b.switch_to_block(key_ready_bb);
        let k_data = self.b.block_params(key_ready_bb)[0];
        let k_len = self.b.block_params(key_ready_bb)[1];
        let k_len64 = self.b.ins().uextend(I64, k_len);
        let k_b0 = self.load_t(I8, k_data, 0);
        let k_b0_sub = self.b.ins().iadd_imm_s(k_b0, -(i64::from(b'0')));
        let not_digit = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, k_b0_sub, 10);
        self.b
            .ins()
            .brif(not_digit, slots_chk_bb, &[], slow_bb, &[]);

        // 3. Load `obj.slots` (`NameDictionaryCell` or `NULL`).
        self.b.switch_to_block(slots_chk_bb);
        let slots_raw = self.load_t(I64, obj_ptr, jcx_offset(OBJECT_SLOTS_OFFSET));
        let null_c = self.iconst64(NULL_BITS);
        let slots_null = self.b.ins().icmp(IntCC::Equal, slots_raw, null_c);
        let slots_nonnull_bb = self.b.create_block();
        self.b
            .ins()
            .brif(slots_null, miss_proto_bb, &[], slots_nonnull_bb, &[]);

        self.b.switch_to_block(slots_nonnull_bb);
        let slots_top = self.b.ins().ushr_imm_s(slots_raw, 48);
        let slots_is_obj = self.b.ins().icmp_imm_s(IntCC::Equal, slots_top, obj_hi);
        self.b
            .ins()
            .brif(slots_is_obj, dict_hdr_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(dict_hdr_bb);
        let dict_ptr = self.untag_pointer(slots_raw);
        let dict_len = self.load_t(I32, dict_ptr, jcx_offset(NAME_DICT_LEN_OFFSET));
        let is_empty = self.b.ins().icmp_imm_s(IntCC::Equal, dict_len, 0);
        self.b
            .ins()
            .brif(is_empty, miss_proto_bb, &[], dict_nonempty_bb, &[]);

        self.b.switch_to_block(dict_nonempty_bb);
        let small_dict = self.b.ins().icmp_imm_s(
            IntCC::UnsignedLessThanOrEqual,
            dict_len,
            INLINE_DICT_MAX_LEN,
        );
        let bcap32 = self.load_t(I32, dict_ptr, jcx_offset(NAME_DICT_BUCKET_CAP_OFFSET));
        let bcap64 = self.b.ins().uextend(I64, bcap32);
        let bbytes = self.b.ins().ishl_imm_s(bcap64, 2);
        let hdr_end = self
            .b
            .ins()
            .iadd_imm_s(dict_ptr, i64::try_from(NAME_DICT_HEADER_SIZE).unwrap_or(32));
        let entries_ptr = self.b.ins().iadd(hdr_end, bbytes);
        self.b.ins().brif(
            small_dict,
            entry_loop_bb,
            &[BlockArg::Value(entries_ptr), BlockArg::Value(dict_len)],
            slow_bb,
            &[],
        );

        // 4. Scan `entries[0..dict_len]` (1..=4 entries).
        self.b.switch_to_block(entry_loop_bb);
        let ep = self.b.block_params(entry_loop_bb)[0];
        let rem = self.b.block_params(entry_loop_bb)[1];
        let ekey = self.load_t(I64, ep, jcx_offset(NAME_DICT_ENTRY_KEY_OFFSET));
        let hole_c = self.iconst64(HOLE_BITS);
        let is_hole = self.b.ins().icmp(IntCC::Equal, ekey, hole_c);
        self.b
            .ins()
            .brif(is_hole, entry_next_bb, &[], entry_nonhole_bb, &[]);

        self.b.switch_to_block(entry_nonhole_bb);
        let ptr_eq = self.b.ins().icmp(IntCC::Equal, ekey, key);
        let check_ek_tag_bb = self.b.create_block();
        self.b
            .ins()
            .brif(ptr_eq, hit_bb, &[BlockArg::Value(ep)], check_ek_tag_bb, &[]);

        self.b.switch_to_block(check_ek_tag_bb);
        let ek_top = self.b.ins().ushr_imm_s(ekey, 48);
        let ek_is_str = self.b.ins().icmp_imm_s(IntCC::Equal, ek_top, ext_hi);
        self.b
            .ins()
            .brif(ek_is_str, entry_str_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(entry_str_bb);
        let ek_ptr = self.untag_pointer(ekey);
        let ek_len_raw = self.load_t(I64, ek_ptr, jcx_offset(JS_STRING_LEN_OFFSET));
        let ek_kind = self.load_t(I8, ek_ptr, jcx_offset(JS_STRING_KIND_OFFSET));
        let ek_is_seq =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, ek_kind, i64::from(JS_STRING_KIND_LATIN1_SEQ));
        let ek_seq_data = self.b.ins().iadd_imm_s(
            ek_ptr,
            i64::try_from(JS_STRING_SEQ_DATA_OFFSET).unwrap_or(64),
        );
        let entry_chk_static_bb = self.b.create_block();
        self.b.ins().brif(
            ek_is_seq,
            entry_l1_bb,
            &[BlockArg::Value(ek_seq_data), BlockArg::Value(ek_len_raw)],
            entry_chk_static_bb,
            &[],
        );

        self.b.switch_to_block(entry_chk_static_bb);
        let ek_is_static =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, ek_kind, i64::from(JS_STRING_KIND_STATIC));
        self.b
            .ins()
            .brif(ek_is_static, entry_static_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(entry_static_bb);
        let ek_static_data =
            self.load_t(I64, ek_ptr, jcx_offset(JS_STRING_STATIC_LATIN1_PTR_OFFSET));
        let ek_static_nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, ek_static_data, 0);
        self.b.ins().brif(
            ek_static_nz,
            entry_l1_bb,
            &[BlockArg::Value(ek_static_data), BlockArg::Value(ek_len_raw)],
            slow_bb,
            &[],
        );

        self.b.switch_to_block(entry_l1_bb);
        let ek_data = self.b.block_params(entry_l1_bb)[0];
        let ek_len = self.b.block_params(entry_l1_bb)[1];
        let len_eq = self.b.ins().icmp(IntCC::Equal, ek_len, k_len64);
        self.b
            .ins()
            .brif(len_eq, entry_b0_bb, &[], entry_next_bb, &[]);

        self.b.switch_to_block(entry_b0_bb);
        let ek_b0 = self.load_t(I8, ek_data, 0);
        let b0_eq = self.b.ins().icmp(IntCC::Equal, ek_b0, k_b0);
        let b0_ok_bb = self.b.create_block();
        self.b.ins().brif(b0_eq, b0_ok_bb, &[], entry_next_bb, &[]);

        self.b.switch_to_block(b0_ok_bb);
        let is_len1 = self.b.ins().icmp_imm_s(IntCC::Equal, k_len, 1);
        let chk_len4_bb = self.b.create_block();
        self.b
            .ins()
            .brif(is_len1, hit_bb, &[BlockArg::Value(ep)], chk_len4_bb, &[]);

        // Straight-line branchless comparison for 2..=8-byte Latin-1 keys (no per-byte loop).
        self.b.switch_to_block(chk_len4_bb);
        let ge4 = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, k_len, 4);
        self.b
            .ins()
            .brif(ge4, entry_cmp_48_bb, &[], entry_cmp_23_bb, &[]);

        // `k_len` is 2 or 3: compare bytes `[0..2]` with `I16` plus last byte `k_len - 1`.
        self.b.switch_to_block(entry_cmp_23_bb);
        let k_w0 = self.load_t(I16, k_data, 0);
        let ek_w0 = self.load_t(I16, ek_data, 0);
        let last_off = self.b.ins().iadd_imm_s(k_len64, -1);
        let k_last_ptr = self.b.ins().iadd(k_data, last_off);
        let ek_last_ptr = self.b.ins().iadd(ek_data, last_off);
        let k_bl = self.load_t(I8, k_last_ptr, 0);
        let ek_bl = self.load_t(I8, ek_last_ptr, 0);
        let w0_eq = self.b.ins().icmp(IntCC::Equal, k_w0, ek_w0);
        let bl_eq = self.b.ins().icmp(IntCC::Equal, k_bl, ek_bl);
        let eq23 = self.b.ins().band(w0_eq, bl_eq);
        self.b
            .ins()
            .brif(eq23, hit_bb, &[BlockArg::Value(ep)], entry_next_bb, &[]);

        // `k_len` is 4..=8: overlapping two-word `I32` compare at `0` and `k_len - 4`.
        self.b.switch_to_block(entry_cmp_48_bb);
        let k_d0 = self.load_t(I32, k_data, 0);
        let ek_d0 = self.load_t(I32, ek_data, 0);
        let tail4_off = self.b.ins().iadd_imm_s(k_len64, -4);
        let k_t4_ptr = self.b.ins().iadd(k_data, tail4_off);
        let ek_t4_ptr = self.b.ins().iadd(ek_data, tail4_off);
        let k_d1 = self.load_t(I32, k_t4_ptr, 0);
        let ek_d1 = self.load_t(I32, ek_t4_ptr, 0);
        let x0 = self.b.ins().bxor(k_d0, ek_d0);
        let x1 = self.b.ins().bxor(k_d1, ek_d1);
        let xdiff = self.b.ins().bor(x0, x1);
        let eq48 = self.b.ins().icmp_imm_s(IntCC::Equal, xdiff, 0);
        self.b
            .ins()
            .brif(eq48, hit_bb, &[BlockArg::Value(ep)], entry_next_bb, &[]);

        self.b.switch_to_block(entry_next_bb);
        let rem_next = self.b.ins().iadd_imm_s(rem, -1);
        let more_entries = self.b.ins().icmp_imm_s(IntCC::NotEqual, rem_next, 0);
        let ep_next = self
            .b
            .ins()
            .iadd_imm_s(ep, i64::try_from(NAME_DICT_ENTRY_SIZE).unwrap_or(24));
        self.b.ins().brif(
            more_entries,
            entry_loop_bb,
            &[BlockArg::Value(ep_next), BlockArg::Value(rem_next)],
            miss_proto_bb,
            &[],
        );

        // 5. Entry matched: verify data property (no getter/setter), non-hole, non-external-RC.
        self.b.switch_to_block(hit_bb);
        let hit_ep = self.b.block_params(hit_bb)[0];
        let attrs = self.load_t(I32, hit_ep, jcx_offset(NAME_DICT_ENTRY_ATTRS_OFFSET));
        let is_acc = self
            .b
            .ins()
            .band_imm_s(attrs, i64::from(SLOT_ATTR_ACCESSOR_MASK));
        let is_data = self.b.ins().icmp_imm_s(IntCC::Equal, is_acc, 0);
        self.b.ins().brif(is_data, hit_val_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(hit_val_bb);
        let val = self.load_t(I64, hit_ep, jcx_offset(NAME_DICT_ENTRY_VALUE_OFFSET));
        let val_hole = self.b.ins().icmp(IntCC::Equal, val, hole_c);
        let val_top = self.b.ins().ushr_imm_s(val, 48);
        let rc_delta = self.b.ins().iadd_imm_s(val_top, -0x7FFD);
        let is_ext_rc = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, rc_delta, 2);
        let need_slow = self.b.ins().bor(val_hole, is_ext_rc);
        self.b
            .ins()
            .brif(need_slow, slow_bb, &[], done_bb, &[BlockArg::Value(val)]);

        // 6. Confirmed own miss: return `undefined` directly if `shape.prototype == null`.
        self.b.switch_to_block(miss_proto_bb);
        let proto = self.load_t(I64, shape_ptr, jcx_offset(SHAPE_PROTOTYPE_OFFSET));
        let proto_null = self.b.ins().icmp(IntCC::Equal, proto, null_c);
        let undef_c = self.iconst64(UNDEFINED_BITS);
        self.b.ins().brif(
            proto_null,
            done_bb,
            &[BlockArg::Value(undef_c)],
            slow_bb,
            &[],
        );

        self.b.switch_to_block(slow_bb);
        let slow_res =
            self.emit_runtime_call_raw(RuntimeFn::GetKeyedGeneric, &[obj, key, mode], fs)?;
        self.b.ins().jump(done_bb, &[BlockArg::Value(slow_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }
}
