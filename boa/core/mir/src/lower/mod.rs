//! MIR-to-Cranelift (CLIF) lowering and native machine-code compilation.
//!
//! Lowers verified [`Func`] SSA graphs into host-native machine code using the uniform C ABI
//! `extern "C" fn(jcx: *mut JitContext, args_ptr: *const u64, out_ret: *mut u64) -> u32`.
//! Every [`Repr::Tagged`] value is registered for Cranelift user stack maps so moving GC
//! can trace and update live heap roots across calls.

mod calls;
mod deopt;
mod dict;
mod fast_self;
mod guards;
mod ops;
#[cfg(test)]
mod tests;

pub use fast_self::is_fast_self_eligible;
use std::cell::RefCell;
use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use boa_jit_abi::{HOLE_BITS, Status, jit_context_offsets};
use cranelift_codegen::Context as ClifContext;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{F64, I8, I32, I64};
use cranelift_codegen::ir::{
    AbiParam, Block, BlockArg, Function, InstBuilder, MemFlagsData, SigRef, Signature, Type,
    UserFuncName, Value,
};
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa, TargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

use crate::index::{BlockId, FsId, HeapRef, ValueId};
use crate::ir::{DeoptReason, Func, IntrinsicOp, Op, Repr, Terminator, TypeSet};
use crate::snapshot::{CompiledFunction, Dependency};
use crate::verify::{DomTree, VerifyError, verify};

/// Cranelift backend optimization level for MIR lowering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptLevel {
    /// Disable backend optimizations for fastest compilation.
    None,
    /// Optimize generated machine code for execution speed.
    Speed,
}

/// Configuration controlling MIR verification, CLIF verification, and optimization level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowerOptions {
    /// Whether to run [`verify`] on the MIR [`Func`] before lowering.
    pub verify_mir: bool,
    /// Whether to run Cranelift's CLIF verifier on the lowered function.
    pub verify_clif: bool,
    /// Cranelift backend optimization level.
    pub opt_level: OptLevel,
    /// Emit compact inline Immix write barriers using constant `IMMIX_BLOCK_MASK` and a single
    /// cold runtime-call block (enabled in live engine execution where `JitContext` always binds
    /// a real Immix heap and runtime table).
    pub inline_immix_wb: bool,
}

impl Default for LowerOptions {
    fn default() -> Self {
        Self {
            verify_mir: cfg!(debug_assertions),
            verify_clif: cfg!(debug_assertions),
            opt_level: OptLevel::Speed,
            inline_immix_wb: false,
        }
    }
}

/// Error returned when lowering or compiling a MIR [`Func`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LowerError {
    /// MIR structural or SSA verification failed prior to lowering.
    VerifyFailed(Vec<VerifyError>),
    /// An unsupported MIR operation or target construct was encountered.
    UnsupportedOp(&'static str),
    /// The host target ISA could not be constructed by Cranelift.
    IsaUnavailable(String),
    /// Cranelift lowering, CLIF verification, or code generation failed.
    Cranelift(String),
}

impl fmt::Display for LowerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VerifyFailed(e) => write!(f, "MIR verification failed with {} error(s)", e.len()),
            Self::UnsupportedOp(op) => write!(f, "unsupported MIR operation: {op}"),
            Self::IsaUnavailable(msg) => write!(f, "target ISA unavailable: {msg}"),
            Self::Cranelift(msg) => write!(f, "cranelift error: {msg}"),
        }
    }
}

impl Error for LowerError {}

/// Value buffer layout recorded for a single cold deoptimization exit.
///
/// Values are written sequentially as 8-byte slots into `JitContext::deopt_buf`: `Tagged`/`Word`
/// as raw 64-bit bits, `Int32` sign-extended to `i64`, `Float64` as IEEE-754 bits, `Bool` as `0`/`1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeoptLayout {
    /// Identifier passed to `RuntimeFn::Deoptimize(jcx, deopt_id)`.
    pub deopt_id: u32,
    /// Frame state associated with this deoptimization site.
    pub fs: FsId,
    /// Diagnostic reason for the deoptimization exit.
    pub reason: DeoptReason,
    /// Representations of the live SSA values written into `deopt_buf`, in slot order.
    pub value_reprs: Vec<Repr>,
}

/// Extra context carried in the 3rd/4th registers (`a1`, `a2`) of a `fast_reg` leaf entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastRegExtra {
    /// 4th register carries positional argument `a2` (`Param(2)`).
    None,
    /// 4th register carries captured environment `ContextCell` bits (`Param(14)`).
    Env,
    /// 4th register carries receiver `this` bits (`Param(15)`).
    This,
    /// 3rd register carries captured environment (`Param(14)`), 4th carries `this` (`Param(15)`).
    EnvAndThis,
}

/// Complete pure-data (`Send`) output of MIR lowering and native compilation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowerOutput {
    /// Compiled native machine code and runtime metadata tables.
    pub compiled: CompiledFunction,
    /// Per-exit deoptimization buffer layouts indexed by [`DeoptLayout::deopt_id`].
    pub deopt_layouts: Vec<DeoptLayout>,
    /// Optional 16-byte-aligned code offset and extra-register mode for the register-passed
    /// lightweight leaf entry `extern "C" fn(jcx, a0, a1, a2|env|this) -> u64` (`HOLE_BITS` on deopt).
    pub fast_reg_offset: Option<(u32, FastRegExtra)>,
}

const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<LowerOutput>();
    assert_send::<DeoptLayout>();
    assert_send::<LowerError>();
};

/// Lowers `func` to Cranelift IR and compiles it to host-native machine code.
///
/// # Errors
/// Returns [`LowerError`] if MIR verification fails, the host ISA is unavailable,
/// or Cranelift fails to verify or compile the lowered function.
#[allow(clippy::trivially_copy_pass_by_ref)]
pub fn lower_and_compile(func: &Func, options: &LowerOptions) -> Result<LowerOutput, LowerError> {
    if options.verify_mir {
        verify(func).map_err(LowerError::VerifyFailed)?;
    }
    let isa = cached_isa(*options)?;
    if func.try_exc_pcs.is_empty()
        && let Some(fast_out) = fast_self::try_lower_and_compile(func, &*isa, *options)?
    {
        return Ok(fast_out);
    }
    let (clif_func, meta) = lower_to_clif(func, &*isa, options.inline_immix_wb)?;
    let (mut code, safepoints, mut meta) = compile_standard_clif(clif_func, meta, &*isa)?;
    let mut fast_reg_offset = None;
    if func.try_exc_pcs.is_empty()
        && let Some(extra) = is_fast_reg_eligible(func)
        && let Ok((fast_clif, next_consts, next_deps)) = lower_to_clif_fast_reg(
            func,
            &*isa,
            extra,
            options.inline_immix_wb,
            meta.constants.clone(),
            meta.dependencies.clone(),
        )
    {
        let clif_ok =
            !options.verify_clif || cranelift_codegen::verify_function(&fast_clif, &*isa).is_ok();
        if clif_ok
            && let Ok(fast_code) = compile_raw_clif(fast_clif, &*isa)
            && let Ok(aligned_off) = u32::try_from((code.len() + 15) & !15)
        {
            pad_trap_to(&mut code, aligned_off as usize);
            code.extend_from_slice(&fast_code);
            meta.constants = next_consts;
            meta.dependencies = next_deps;
            fast_reg_offset = Some((aligned_off, extra));
        }
    }
    Ok(LowerOutput {
        compiled: CompiledFunction {
            code,
            deopt_table: meta.deopt_table,
            safepoints,
            handlers: Vec::new(),
            constants: meta.constants,
            dependencies: meta.dependencies,
        },
        deopt_layouts: meta.deopt_layouts,
        fast_reg_offset,
    })
}

type SafepointRecords = Vec<(u32, Box<[u32]>, Option<FsId>)>;

fn compile_standard_clif(
    clif_func: Function,
    meta: LowerMeta,
    isa: &dyn TargetIsa,
) -> Result<(Vec<u8>, SafepointRecords, LowerMeta), LowerError> {
    let compile_with = |ctx: &mut ClifContext| -> Result<(Vec<u8>, SafepointRecords), LowerError> {
        ctx.clear();
        ctx.func = clif_func;
        let compiled = ctx
            .compile(isa, &mut ControlPlane::default())
            .map_err(|err| LowerError::Cranelift(format!("{:?}", err.inner)))?;
        if !compiled.buffer.relocs().is_empty() {
            return Err(LowerError::Cranelift(
                "compiled code unexpectedly requires external relocations".to_owned(),
            ));
        }
        let safepoints = compiled
            .buffer
            .user_stack_maps()
            .iter()
            .enumerate()
            .map(|(idx, &(code_offset, _sp_to_fp, ref map))| {
                let offsets: Box<[u32]> = map.entries().map(|(_ty, offset)| offset).collect();
                let lazy_fs = meta.call_frame_states.get(idx).copied().flatten();
                (code_offset, offsets, lazy_fs)
            })
            .collect();
        let code = compiled.code_buffer().to_vec();
        ctx.clear();
        Ok((code, safepoints))
    };
    let (code, safepoints) = CLIF_CTX_CACHE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            compile_with(&mut guard)
        } else {
            let mut fallback = ClifContext::new();
            compile_with(&mut fallback)
        }
    })?;
    Ok((code, safepoints, meta))
}

fn compile_raw_clif(clif_func: Function, isa: &dyn TargetIsa) -> Result<Vec<u8>, LowerError> {
    let compile_with = |ctx: &mut ClifContext| -> Result<Vec<u8>, LowerError> {
        ctx.clear();
        ctx.func = clif_func;
        let compiled = ctx
            .compile(isa, &mut ControlPlane::default())
            .map_err(|err| LowerError::Cranelift(format!("{:?}", err.inner)))?;
        if !compiled.buffer.relocs().is_empty() {
            return Err(LowerError::Cranelift(
                "fast_reg entry unexpectedly requires external relocations".to_owned(),
            ));
        }
        let code = compiled.code_buffer().to_vec();
        ctx.clear();
        Ok(code)
    };
    CLIF_CTX_CACHE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            compile_with(&mut guard)
        } else {
            let mut fallback = ClifContext::new();
            compile_with(&mut fallback)
        }
    })
}

/// Pads `code` up to `aligned_off` with architecture-native trap instructions (`INT3` on x86-64,
/// 4-byte `BRK #0` on `AArch64`).
pub(super) fn pad_trap_to(code: &mut Vec<u8>, aligned_off: usize) {
    #[cfg(target_arch = "aarch64")]
    {
        const A64_BRK_0: [u8; 4] = 0xD420_0000_u32.to_le_bytes();
        while code.len() + 4 <= aligned_off {
            code.extend_from_slice(&A64_BRK_0);
        }
        code.resize(aligned_off, 0);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        code.resize(aligned_off, 0xCC);
    }
}

/// Returns `Some(extra)` when `func` is a no-GC, no-alloc leaf eligible for the register-passed
/// callback entry `extern "C" fn(jcx, a0, a1, a2|env|this) -> u64` (`HOLE_BITS` on deopt).
///
/// Write-barrier-free `Op::StoreField(_, _, _, _, false)` stores are permitted only when no
/// possible bailout (guarded instruction, `Terminator::Deopt`, or loop-header interrupt poll) is
/// reachable after any store, guaranteeing deopt replay never duplicates a side effect.
fn is_fast_reg_eligible(func: &Func) -> Option<FastRegExtra> {
    const ENV_PARAM_IDX: u16 = 14;
    const THIS_PARAM_IDX: u16 = 15;
    if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        return None;
    }
    let block_count = func.blocks.len();
    let mut extra = FastRegExtra::None;
    let mut max_arg = 0u16;
    let mut has_store = vec![false; block_count];
    let mut block_has_bailout = vec![false; block_count];
    let mut any_store = false;

    for (bid, block) in func.blocks.iter_enumerated() {
        let mut seen_store = false;
        for &iid in &block.insts {
            let inst = &func.insts[iid];
            let can_bail = inst.fs.is_some();
            if can_bail {
                block_has_bailout[bid.index()] = true;
                if seen_store {
                    return None;
                }
            }
            match &inst.op {
                Op::Param(idx) => match *idx {
                    0..3 => max_arg = max_arg.max(*idx + 1),
                    ENV_PARAM_IDX => {
                        extra = match extra {
                            FastRegExtra::None | FastRegExtra::Env => FastRegExtra::Env,
                            FastRegExtra::This | FastRegExtra::EnvAndThis => {
                                FastRegExtra::EnvAndThis
                            }
                        };
                    }
                    THIS_PARAM_IDX => {
                        extra = match extra {
                            FastRegExtra::None | FastRegExtra::This => FastRegExtra::This,
                            FastRegExtra::Env | FastRegExtra::EnvAndThis => {
                                FastRegExtra::EnvAndThis
                            }
                        };
                    }
                    _ => return None,
                },
                Op::StoreField(..)
                | Op::StoreFieldChecked(..)
                | Op::StoreFieldRc(..)
                | Op::StoreElement(..) => {
                    seen_store = true;
                    has_store[bid.index()] = true;
                    any_store = true;
                }
                Op::LoadFrameReg(_)
                | Op::StoreHeaderShape(..)
                | Op::StoreTypedElement(..)
                | Op::StoreTypedRaw(..)
                | Op::Allocate(..)
                | Op::AllocElements(..)
                | Op::CallSelf(..)
                | Op::CallJs(..)
                | Op::CallNative(..)
                | Op::CallRuntime(..)
                | Op::Intrinsic(IntrinsicOp::SetArrayLength(..)) => return None,
                _ => {}
            }
        }
        if matches!(block.term, Terminator::Deopt { .. }) {
            block_has_bailout[bid.index()] = true;
            if seen_store {
                return None;
            }
        }
    }
    if (extra == FastRegExtra::EnvAndThis && max_arg > 1)
        || (matches!(extra, FastRegExtra::Env | FastRegExtra::This) && max_arg > 2)
    {
        return None;
    }
    if any_store {
        let dom = DomTree::compute(func);
        for (bid, block) in func.blocks.iter_enumerated() {
            block.term.visit_edges(|target, _| {
                if dom.dominates(target, bid) {
                    block_has_bailout[target.index()] = true;
                }
            });
        }
        let mut visited = vec![false; block_count];
        let mut worklist = Vec::new();
        for (bid, block) in func.blocks.iter_enumerated() {
            if has_store[bid.index()] {
                block.term.visit_edges(|target, _| {
                    if !visited[target.index()] {
                        visited[target.index()] = true;
                        worklist.push(target);
                    }
                });
            }
        }
        while let Some(cur) = worklist.pop() {
            if block_has_bailout[cur.index()] {
                return None;
            }
            func.blocks[cur].term.visit_edges(|target, _| {
                if !visited[target.index()] {
                    visited[target.index()] = true;
                    worklist.push(target);
                }
            });
        }
    }
    Some(extra)
}

/// Lowers `func` to textual Cranelift IR (CLIF) without emitting machine code.
///
/// # Errors
/// Returns [`LowerError`] if MIR verification fails, the host ISA is unavailable,
/// or CLIF verification fails when enabled.
#[allow(clippy::trivially_copy_pass_by_ref)]
pub fn lower_to_clif_text(func: &Func, options: &LowerOptions) -> Result<String, LowerError> {
    let (isa, clif_func, _meta) = prepare_clif(func, *options)?;
    if options.verify_clif {
        cranelift_codegen::verify_function(&clif_func, &*isa)
            .map_err(|errs| LowerError::Cranelift(errs.to_string()))?;
    }
    Ok(clif_func.display().to_string())
}

thread_local! {
    static ISA_CACHE: RefCell<HashMap<(OptLevel, bool), OwnedTargetIsa>> =
        RefCell::new(HashMap::new());
    static CLIF_CTX_CACHE: RefCell<ClifContext> = RefCell::new(ClifContext::new());
    static BUILDER_CTX_CACHE: RefCell<FunctionBuilderContext> =
        RefCell::new(FunctionBuilderContext::new());
}

/// Releases peak-sized Cranelift compiler scratch arenas retained in thread-local caches.
pub fn clear_thread_caches() {
    CLIF_CTX_CACHE.with(|cell| {
        if let Ok(mut ctx) = cell.try_borrow_mut() {
            *ctx = ClifContext::new();
        }
    });
    BUILDER_CTX_CACHE.with(|cell| {
        if let Ok(mut bctx) = cell.try_borrow_mut() {
            *bctx = FunctionBuilderContext::new();
        }
    });
}

fn prepare_clif(
    func: &Func,
    options: LowerOptions,
) -> Result<(OwnedTargetIsa, Function, LowerMeta), LowerError> {
    if options.verify_mir {
        verify(func).map_err(LowerError::VerifyFailed)?;
    }
    let isa = cached_isa(options)?;
    let (clif_func, meta) = lower_to_clif(func, &*isa, options.inline_immix_wb)?;
    Ok((isa, clif_func, meta))
}

fn cached_isa(options: LowerOptions) -> Result<OwnedTargetIsa, LowerError> {
    let key = (options.opt_level, options.verify_clif);
    ISA_CACHE.with(|cell| {
        if let Ok(mut map) = cell.try_borrow_mut() {
            if let Some(isa) = map.get(&key) {
                return Ok(Arc::clone(isa));
            }
            let isa = build_isa(options)?;
            map.insert(key, Arc::clone(&isa));
            Ok(isa)
        } else {
            build_isa(options)
        }
    })
}

fn build_isa(options: LowerOptions) -> Result<OwnedTargetIsa, LowerError> {
    let mut flags = settings::builder();
    let opt = match options.opt_level {
        OptLevel::None => "none",
        OptLevel::Speed => "speed",
    };
    let settings_list = [
        ("opt_level", opt),
        (
            "enable_verifier",
            if options.verify_clif { "true" } else { "false" },
        ),
        ("preserve_frame_pointers", "true"),
        ("enable_probestack", "true"),
        ("probestack_strategy", "inline"),
    ];
    for (name, val) in settings_list {
        flags
            .set(name, val)
            .map_err(|e| LowerError::IsaUnavailable(format!("setting {name}={val}: {e}")))?;
    }
    let isa = cranelift_native::builder()
        .map_err(|msg| LowerError::IsaUnavailable(msg.to_owned()))?
        .finish(settings::Flags::new(flags))
        .map_err(|e| LowerError::IsaUnavailable(e.to_string()))?;
    if isa.pointer_type() != I64 {
        return Err(LowerError::IsaUnavailable(
            "boa_mir lowering requires a 64-bit host target".to_owned(),
        ));
    }
    Ok(isa)
}

pub(super) type ValRes = Result<Value, LowerError>;
pub(super) type OptVal = Result<Option<Value>, LowerError>;

#[derive(Default)]
pub(super) struct LowerMeta {
    pub(super) constants: Vec<HeapRef>,
    pub(super) dependencies: Vec<Dependency>,
    pub(super) deopt_layouts: Vec<DeoptLayout>,
    pub(super) deopt_table: Vec<(u32, FsId, DeoptReason)>,
    pub(super) call_frame_states: Vec<Option<FsId>>,
}

#[derive(Default)]
pub(super) struct SigCache {
    pub(super) rt: HashMap<usize, SigRef>,
    pub(super) deopt: Option<SigRef>,
    pub(super) wb: Option<SigRef>,
    pub(super) self_call: Option<SigRef>,
}

pub(super) struct PendingDeopt {
    pub(super) block: Block,
    pub(super) deopt_id: u32,
    pub(super) live_values: Vec<ValueId>,
    pub(super) call_ret: Option<Value>,
}

#[derive(Clone, Copy)]
pub(super) enum EntryMode {
    Standard,
    FastReg {
        extra: FastRegExtra,
        reg_params: [Value; 3],
        deopt_hole_bb: Option<Block>,
    },
}

pub(super) struct Lowerer<'a, 'b> {
    pub(super) func: &'a Func,
    pub(super) b: FunctionBuilder<'b>,
    pub(super) call_conv: CallConv,
    pub(super) ptr_ty: Type,
    pub(super) mode: EntryMode,
    pub(super) inline_immix_wb: bool,
    pub(super) jcx: Value,
    pub(super) args_ptr: Value,
    pub(super) out_ret: Value,
    /// Entry-cached `JitContext::requests_flags_ptr` for functions that cannot attach new host
    /// interrupt handles mid-execution (no `CallJs`/`CallNative`/`ConstructGeneric`), saving a
    /// dependent pointer load on every loop back-edge poll.
    pub(super) cached_req_ptr: Option<Value>,
    pub(super) blocks: Vec<Option<Block>>,
    pub(super) values: Vec<Option<Value>>,
    pub(super) const_map: HashMap<HeapRef, usize>,
    pub(super) deopt_dedup: HashMap<(FsId, DeoptReason), Block>,
    pub(super) pending_deopts: Vec<PendingDeopt>,
    pub(super) exception_block: Option<Block>,
    pub(super) sigs: SigCache,
    pub(super) meta: LowerMeta,
}

fn func_may_attach_requests(func: &Func) -> bool {
    func.insts.iter_enumerated().any(|(_, inst)| {
        matches!(
            inst.op,
            Op::CallJs(..)
                | Op::CallNative(..)
                | Op::CallRuntime(boa_jit_abi::RuntimeFn::ConstructGeneric, _)
        )
    })
}

fn lower_to_clif(
    func: &Func,
    isa: &dyn TargetIsa,
    inline_immix_wb: bool,
) -> Result<(Function, LowerMeta), LowerError> {
    let (call_conv, ptr_ty) = (CallConv::triple_default(isa.triple()), isa.pointer_type());
    let mut sig = Signature::new(call_conv);
    sig.params.extend([AbiParam::new(ptr_ty); 3]);
    sig.returns.push(AbiParam::new(I32));
    let cache_req = !func_may_attach_requests(func);

    let mut clif_func = Function::with_name_signature(UserFuncName::default(), sig);
    let mut build_with = |bctx: &mut FunctionBuilderContext| -> Result<LowerMeta, LowerError> {
        let mut builder = FunctionBuilder::new(&mut clif_func, bctx);

        let prologue = builder.create_block();
        builder.append_block_params_for_function_params(prologue);
        builder.switch_to_block(prologue);
        let p = builder.block_params(prologue);
        let (jcx, args_ptr, out_ret) = (p[0], p[1], p[2]);
        let cached_req_ptr = cache_req.then(|| {
            builder.ins().load(
                ptr_ty,
                MemFlagsData::trusted(),
                jcx,
                jcx_offset(jit_context_offsets::REQUESTS_FLAGS_PTR),
            )
        });

        let lowerer = Lowerer {
            func,
            b: builder,
            call_conv,
            ptr_ty,
            mode: EntryMode::Standard,
            inline_immix_wb,
            jcx,
            args_ptr,
            out_ret,
            cached_req_ptr,
            blocks: vec![None; func.blocks.len()],
            values: vec![None; func.values.len()],
            const_map: HashMap::new(),
            deopt_dedup: HashMap::new(),
            pending_deopts: Vec::new(),
            exception_block: None,
            sigs: SigCache::default(),
            meta: LowerMeta::default(),
        };
        lowerer.run(isa)
    };
    let meta = BUILDER_CTX_CACHE.with(|cell| {
        if let Ok(mut bctx) = cell.try_borrow_mut() {
            build_with(&mut bctx)
        } else {
            let mut fallback = FunctionBuilderContext::new();
            build_with(&mut fallback)
        }
    })?;
    Ok((clif_func, meta))
}

fn lower_to_clif_fast_reg(
    func: &Func,
    isa: &dyn TargetIsa,
    extra: FastRegExtra,
    inline_immix_wb: bool,
    shared_consts: Vec<HeapRef>,
    shared_deps: Vec<Dependency>,
) -> Result<(Function, Vec<HeapRef>, Vec<Dependency>), LowerError> {
    let (call_conv, ptr_ty) = (CallConv::triple_default(isa.triple()), isa.pointer_type());
    let mut sig = Signature::new(call_conv);
    sig.params.extend([
        AbiParam::new(ptr_ty),
        AbiParam::new(I64),
        AbiParam::new(I64),
        AbiParam::new(I64),
    ]);
    sig.returns.push(AbiParam::new(I64));

    let mut const_map = HashMap::with_capacity(shared_consts.len());
    for (idx, &href) in shared_consts.iter().enumerate() {
        const_map.insert(href, idx);
    }
    let init_meta = LowerMeta {
        constants: shared_consts,
        dependencies: shared_deps,
        ..LowerMeta::default()
    };

    let mut clif_func = Function::with_name_signature(UserFuncName::default(), sig);
    let build_with = |bctx: &mut FunctionBuilderContext| -> Result<LowerMeta, LowerError> {
        let mut builder = FunctionBuilder::new(&mut clif_func, bctx);

        let prologue = builder.create_block();
        builder.append_block_params_for_function_params(prologue);
        builder.switch_to_block(prologue);
        let p = builder.block_params(prologue);
        let (jcx, a0, a1, a2) = (p[0], p[1], p[2], p[3]);
        let cached_req_ptr = Some(builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            jcx,
            jcx_offset(jit_context_offsets::REQUESTS_FLAGS_PTR),
        ));

        let lowerer = Lowerer {
            func,
            b: builder,
            call_conv,
            ptr_ty,
            mode: EntryMode::FastReg {
                extra,
                reg_params: [a0, a1, a2],
                deopt_hole_bb: None,
            },
            inline_immix_wb,
            jcx,
            args_ptr: jcx,
            out_ret: jcx,
            cached_req_ptr,
            blocks: vec![None; func.blocks.len()],
            values: vec![None; func.values.len()],
            const_map,
            deopt_dedup: HashMap::new(),
            pending_deopts: Vec::new(),
            exception_block: None,
            sigs: SigCache::default(),
            meta: init_meta,
        };
        lowerer.run(isa)
    };
    let meta = BUILDER_CTX_CACHE.with(|cell| {
        if let Ok(mut bctx) = cell.try_borrow_mut() {
            build_with(&mut bctx)
        } else {
            let mut fallback = FunctionBuilderContext::new();
            build_with(&mut fallback)
        }
    })?;
    Ok((clif_func, meta.constants, meta.dependencies))
}

impl Lowerer<'_, '_> {
    fn run(mut self, isa: &dyn TargetIsa) -> Result<LowerMeta, LowerError> {
        let dom = DomTree::compute(self.func);
        let rpo = dom.rpo();
        if rpo.is_empty() {
            return Err(LowerError::Cranelift("no reachable entry block".to_owned()));
        }
        let entry_mir = self.func.entry;
        if !self.func.blocks[entry_mir].params.is_empty() {
            return Err(LowerError::Cranelift(
                "entry block must not declare block parameters".to_owned(),
            ));
        }

        for &bid in rpo {
            let bb = self.b.create_block();
            self.blocks[bid.index()] = Some(bb);
            for &pv in &self.func.blocks[bid].params {
                let ty = repr_to_clif(self.func.values[pv].repr, self.ptr_ty);
                let cv = self.b.append_block_param(bb, ty);
                self.bind_value(pv, cv);
            }
        }
        let entry_clif = self.clif_block(entry_mir)?;
        self.b.ins().jump(entry_clif, &[]);

        let mut rpo_pos = vec![usize::MAX; self.func.blocks.len()];
        for (pos, &bid) in rpo.iter().enumerate() {
            rpo_pos[bid.index()] = pos;
        }
        let mut is_loop_header = vec![false; self.func.blocks.len()];
        for (pos, &bid) in rpo.iter().enumerate() {
            let mut mark = |target: BlockId| {
                if rpo_pos[target.index()] <= pos {
                    is_loop_header[target.index()] = true;
                }
            };
            match &self.func.blocks[bid].term {
                Terminator::Jump { target, .. } => mark(*target),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } => {
                    mark(*then_target);
                    mark(*else_target);
                }
                Terminator::Switch {
                    cases,
                    default_target,
                    ..
                } => {
                    for (_, target, _) in cases {
                        mark(*target);
                    }
                    mark(*default_target);
                }
                Terminator::Return(_) | Terminator::Deopt { .. } => {}
            }
        }

        for &bid in rpo {
            let bb = self.clif_block(bid)?;
            self.b.switch_to_block(bb);
            if is_loop_header[bid.index()] {
                self.emit_requests_poll();
            }
            let insts = &self.func.blocks[bid].insts;
            for (idx, &iid) in insts.iter().enumerate() {
                self.lower_inst(iid, &insts[idx + 1..])?;
            }
            self.lower_terminator(&self.func.blocks[bid].term)?;
        }

        if let EntryMode::FastReg {
            deopt_hole_bb: Some(bb),
            ..
        } = self.mode
        {
            self.b.switch_to_block(bb);
            let hole = self.iconst64(HOLE_BITS);
            self.b.ins().return_(&[hole]);
        } else {
            self.emit_pending_deopts()?;
            if let Some(bb) = self.exception_block {
                self.b.switch_to_block(bb);
                self.ret_status(Status::Exception);
            }
        }
        self.b.seal_all_blocks();
        self.b.finalize(isa.frontend_config());
        Ok(self.meta)
    }

    fn lower_terminator(&mut self, term: &Terminator) -> Result<(), LowerError> {
        match term {
            Terminator::Jump { target, args } => {
                let (dst, a) = (self.clif_block(*target)?, self.block_args(args)?);
                self.b.ins().jump(dst, &a);
            }
            Terminator::Branch {
                cond,
                then_target,
                then_args,
                else_target,
                else_args,
            } => {
                let c = self.clif_val(*cond)?;
                let (tb, eb) = (
                    self.clif_block(*then_target)?,
                    self.clif_block(*else_target)?,
                );
                let (ta, ea) = (self.block_args(then_args)?, self.block_args(else_args)?);
                self.b.ins().brif(c, tb, &ta, eb, &ea);
            }
            Terminator::Switch {
                discr,
                cases,
                default_target,
                default_args,
            } => self.lower_switch(*discr, cases, *default_target, default_args)?,
            Terminator::Return(val) => {
                let ret = self.clif_val(*val)?;
                if matches!(self.mode, EntryMode::FastReg { .. }) {
                    self.b.ins().return_(&[ret]);
                } else {
                    self.store_t(ret, self.out_ret, 0);
                    self.ret_status(Status::Ok);
                }
            }
            Terminator::Deopt { fs, reason } => {
                let deopt_bb = self.register_deopt(*fs, *reason)?;
                self.b.ins().jump(deopt_bb, &[]);
            }
        }
        Ok(())
    }

    fn lower_switch(
        &mut self,
        discr: ValueId,
        cases: &[(i32, BlockId, Vec<ValueId>)],
        default_target: BlockId,
        default_args: &[ValueId],
    ) -> Result<(), LowerError> {
        let d = self.clif_val(discr)?;
        let (def_bb, def_args) = (
            self.clif_block(default_target)?,
            self.block_args(default_args)?,
        );
        if cases.is_empty() {
            self.b.ins().jump(def_bb, &def_args);
            return Ok(());
        }
        for (idx, (val, target, args)) in cases.iter().enumerate() {
            let cmp = self.b.ins().icmp_imm_s(IntCC::Equal, d, i64::from(*val));
            let (tb, ta) = (self.clif_block(*target)?, self.block_args(args)?);
            if idx + 1 == cases.len() {
                self.b.ins().brif(cmp, tb, &ta, def_bb, &def_args);
            } else {
                let next_bb = self.b.create_block();
                self.b.ins().brif(cmp, tb, &ta, next_bb, &[]);
                self.b.switch_to_block(next_bb);
            }
        }
        Ok(())
    }

    pub(super) fn import_sig(&mut self, params: &[Type], ret: Option<Type>) -> SigRef {
        let mut sig = Signature::new(self.call_conv);
        sig.params.extend(params.iter().copied().map(AbiParam::new));
        if let Some(r) = ret {
            sig.returns.push(AbiParam::new(r));
        }
        self.b.import_signature(sig)
    }
    pub(super) fn bind_value(&mut self, vid: ValueId, cv: Value) {
        if self.func.values[vid].repr == Repr::Tagged {
            let ty = self.func.values[vid].ty;
            if ty.is_empty() || ty.intersects(TypeSet::OBJECT | TypeSet::STRING) {
                self.b.declare_value_needs_stack_map(cv);
            }
        }
        self.values[vid.index()] = Some(cv);
    }
    pub(super) fn clif_val(&self, vid: ValueId) -> ValRes {
        self.values
            .get(vid.index())
            .copied()
            .flatten()
            .ok_or_else(|| LowerError::Cranelift(format!("undefined SSA value {vid}")))
    }
    pub(super) fn clif_block(&self, bid: BlockId) -> Result<Block, LowerError> {
        self.blocks
            .get(bid.index())
            .copied()
            .flatten()
            .ok_or_else(|| LowerError::Cranelift(format!("undefined block {bid}")))
    }
    pub(super) fn block_args(&self, args: &[ValueId]) -> Result<Vec<BlockArg>, LowerError> {
        args.iter()
            .map(|&v| self.clif_val(v).map(BlockArg::Value))
            .collect()
    }
    pub(super) fn iconst64(&mut self, bits: u64) -> Value {
        self.b.ins().iconst(I64, bits.cast_signed())
    }
    pub(super) fn load_t(&mut self, ty: Type, ptr: Value, off: i32) -> Value {
        self.b.ins().load(ty, MemFlagsData::trusted(), ptr, off)
    }
    pub(super) fn store_t(&mut self, val: Value, ptr: Value, off: i32) {
        self.b.ins().store(MemFlagsData::trusted(), val, ptr, off);
    }
    pub(super) fn cold_block(&mut self) -> Block {
        let bb = self.b.create_block();
        self.b.set_cold_block(bb);
        bb
    }
    pub(super) fn br_nz(&mut self, val: Value, nz_bb: Block, z_bb: Block) {
        let cond = self.b.ins().icmp_imm_s(IntCC::NotEqual, val, 0);
        self.b.ins().brif(cond, nz_bb, &[], z_bb, &[]);
    }
    pub(super) fn ret_status(&mut self, status: Status) {
        let code = self.b.ins().iconst(I32, i64::from(status as u32));
        self.b.ins().return_(&[code]);
    }
    pub(super) fn load_jcx_ptr(&mut self, byte_offset: usize) -> Value {
        self.load_t(self.ptr_ty, self.jcx, jcx_offset(byte_offset))
    }
    pub(super) fn load_heap_ref(&mut self, href: HeapRef) -> ValRes {
        let idx = *self.const_map.entry(href).or_insert_with(|| {
            let next = self.meta.constants.len();
            self.meta.constants.push(href);
            next
        });
        let pool = self.load_jcx_ptr(jit_context_offsets::CONST_POOL);
        let off = idx
            .checked_mul(8)
            .and_then(|b| i32::try_from(b).ok())
            .ok_or_else(|| LowerError::Cranelift("constant pool offset overflow".to_owned()))?;
        Ok(self.load_t(I64, pool, off))
    }
    pub(super) fn record_dependency(&mut self, dep: Dependency) {
        if !self.meta.dependencies.contains(&dep) {
            self.meta.dependencies.push(dep);
        }
    }
    pub(super) fn exception_exit_block(&mut self) -> Block {
        if let Some(bb) = self.exception_block {
            bb
        } else {
            let bb = self.cold_block();
            self.exception_block = Some(bb);
            bb
        }
    }

    pub(super) fn fast_reg_exit_block(&mut self) -> Block {
        if let EntryMode::FastReg {
            ref mut deopt_hole_bb,
            ..
        } = self.mode
        {
            if let Some(bb) = *deopt_hole_bb {
                return bb;
            }
            let bb = self.b.create_block();
            self.b.set_cold_block(bb);
            if let EntryMode::FastReg {
                ref mut deopt_hole_bb,
                ..
            } = self.mode
            {
                *deopt_hole_bb = Some(bb);
            }
            return bb;
        }
        self.exception_exit_block()
    }
}

pub(super) const fn repr_to_clif(repr: Repr, ptr_ty: Type) -> Type {
    match repr {
        Repr::Tagged => I64,
        Repr::Int32 => I32,
        Repr::Float64 => F64,
        Repr::Bool => I8,
        Repr::Word => ptr_ty,
    }
}

pub(super) fn jcx_offset(offset: usize) -> i32 {
    i32::try_from(offset).expect("JitContext field offset always fits in i32")
}
