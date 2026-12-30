//! Per-frame WebGL dynamic uniform ring buffer, bind group cache keys, and deferred render pass
//! command batching.

use std::num::NonZeroU64;
use std::sync::Arc;

/// Initial size of the persistent dynamic uniform buffer (256 KiB = 1024 x 256B draw slices).
const INITIAL_UNIFORM_POOL_BYTES: u64 = 256 * 1024;

/// Maximum number of draws buffered in a single deferred render pass before auto-flushing.
pub const MAX_BATCHED_DRAWS: usize = 1024;

/// Persistent CPU-staged + GPU-backed dynamic uniform buffer shared across all WebGL draws.
///
/// Each distinct consecutive snapshot starts at an aligned dynamic offset; a single
/// `queue.write_buffer` uploads the entire batch right before submitting the frame's command
/// encoder.
pub struct UniformRingPool {
    pub gpu_buffer: wgpu::Buffer,
    pub capacity: u64,
    pub generation: u64,
    pub alignment: usize,
    pub cpu_bytes: Vec<u8>,
    last_offset: usize,
}

impl UniformRingPool {
    pub fn new(device: &wgpu::Device) -> Self {
        let alignment = (device.limits().min_uniform_buffer_offset_alignment as usize).max(256);
        let capacity = INITIAL_UNIFORM_POOL_BYTES;
        let gpu_buffer = create_pool_buffer(device, capacity);
        Self {
            gpu_buffer,
            capacity,
            generation: 1,
            alignment,
            cpu_bytes: Vec::with_capacity(16 * 1024),
            last_offset: 0,
        }
    }

    /// Attempts to append `sys_hdr` (16 bytes) + `uniform_tail` padded to `binding_size`.
    ///
    /// Returns `Some(dynamic_offset)` if it fits in `capacity`, or `None` if the caller must
    /// flush the current batch (and possibly grow the pool) before retrying.
    pub fn try_alloc(
        &mut self,
        sys_hdr: &[u8; 16],
        program_uniforms: &[u8],
        binding_size: u64,
    ) -> Option<u32> {
        let bind_len = (binding_size as usize).max(16);
        // 只复用本批最后一个完整快照，提交时失效。系统头含目标高度、翻转和深度，
        // 必须与实际 uniform 字节一起比较。截短、补零路径继续单独分配。
        let last = &self.cpu_bytes[self.last_offset..];
        if last.len() == bind_len
            && program_uniforms.len() == bind_len
            && last[..16] == sys_hdr[..]
            && last[16..] == program_uniforms[16..]
        {
            return Some(self.last_offset as u32);
        }
        let aligned = align_up(self.cpu_bytes.len(), self.alignment);
        if (aligned + bind_len) as u64 > self.capacity {
            return None;
        }
        self.cpu_bytes.resize(aligned, 0);
        self.cpu_bytes.extend_from_slice(sys_hdr);
        let body = if program_uniforms.len() > 16 {
            let take = (program_uniforms.len() - 16).min(bind_len - 16);
            &program_uniforms[16..16 + take]
        } else {
            &[]
        };
        self.cpu_bytes.extend_from_slice(body);
        self.cpu_bytes.resize(aligned + bind_len, 0);
        self.last_offset = aligned;
        Some(aligned as u32)
    }

    /// Ensures the GPU buffer can hold at least `min_bytes` (must be called only when no pending
    /// draws reference the old buffer). Returns `true` when the GPU buffer was reallocated.
    pub fn ensure_capacity(&mut self, device: &wgpu::Device, min_bytes: u64) -> bool {
        if min_bytes <= self.capacity {
            return false;
        }
        let mut new_cap = self.capacity;
        while new_cap < min_bytes {
            new_cap = new_cap.saturating_mul(2);
        }
        self.gpu_buffer = create_pool_buffer(device, new_cap);
        self.capacity = new_cap;
        self.generation = self.generation.wrapping_add(1).max(1);
        true
    }

    /// Uploads all staged draw uniforms in one `queue.write_buffer` call and resets the cursor.
    pub fn upload_and_reset(&mut self, queue: &wgpu::Queue) {
        if self.cpu_bytes.is_empty() {
            return;
        }
        let padded = align_up(self.cpu_bytes.len(), 4);
        if padded > self.cpu_bytes.len() {
            self.cpu_bytes.resize(padded, 0);
        }
        queue.write_buffer(&self.gpu_buffer, 0, &self.cpu_bytes);
        self.cpu_bytes.clear();
        self.last_offset = 0;
    }
}

fn create_pool_buffer(device: &wgpu::Device, capacity: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("webgl-uniform-pool"),
        size: capacity,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

#[inline]
fn align_up(value: usize, align: usize) -> usize {
    value.div_ceil(align) * align
}

/// Cache key for WebGL bind group 0 (dynamic default uniform pool + sampled textures/samplers).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Bg0Key {
    pub program_id: u32,
    pub program_gen: u64,
    pub pool_gen: u64,
    /// `(tex_id, tex_gen, sampler_id, sampler_gen)` per shader sampler slot.
    pub samplers: Vec<(u32, u64, u32, u64)>,
}

impl Bg0Key {
    /// 旧的绑定组会强引用整张纹理。替换存储时只淘汰引用它的项。
    pub(super) fn uses_texture(&self, id: u32) -> bool {
        self.samplers.iter().any(|slot| slot.0 == id)
    }
}

/// Cache key for WebGL bind group 1 (uniform buffer objects).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Bg1Key {
    pub program_id: u32,
    pub program_gen: u64,
    /// `(buffer_id, buffer_gen, offset, size)` per uniform block binding.
    pub ubos: Vec<(u32, u64, u64, Option<NonZeroU64>)>,
}

/// Draw call geometry command stored inside a deferred [`PendingPass`].
pub enum RecordedDrawCmd {
    Arrays {
        first: u32,
        count: u32,
    },
    Indexed {
        buffer: wgpu::Buffer,
        format: wgpu::IndexFormat,
        byte_offset: u64,
        count: u32,
    },
}

/// One recorded draw call awaiting encoding into a batched `wgpu::RenderPass`.
pub struct RecordedDraw {
    pub pipeline: Arc<wgpu::RenderPipeline>,
    pub bg0: Arc<wgpu::BindGroup>,
    pub uniform_offset: u32,
    pub bg1: Option<Arc<wgpu::BindGroup>>,
    pub vbufs: Vec<(wgpu::Buffer, u64)>,
    pub cmd: RecordedDrawCmd,
    pub instance_count: u32,
    pub viewport: Option<[f32; 6]>,
    pub scissor: [u32; 4],
    pub blend_color: [f32; 4],
    pub stencil_ref: u32,
}

/// 记录整批已引用的采样纹理。不同编号可以撞位，只会多做一次保守提交。
/// 绑定组缓存会淘汰，不能事后通过缓存判断待提交命令的依赖。
#[derive(Default, Clone, Copy)]
pub(super) struct SampledTextures(u64);

impl SampledTextures {
    pub(super) fn insert(&mut self, id: u32) {
        if id != 0 {
            self.0 |= 1_u64.wrapping_shl(id);
        }
    }
}

/// Deferred render pass accumulating an optional initial clear plus consecutive draws targeting
/// the same framebuffer.
pub struct PendingPass {
    pub target_fbo: u32,
    pub is_fbo: bool,
    pub clear_color: Option<wgpu::Color>,
    pub clear_depth: Option<f32>,
    pub clear_stencil: Option<u32>,
    pub draws: Vec<RecordedDraw>,
    sampled: SampledTextures,
}

impl PendingPass {
    pub fn new(target_fbo: u32, is_fbo: bool) -> Self {
        Self {
            target_fbo,
            is_fbo,
            clear_color: None,
            clear_depth: None,
            clear_stencil: None,
            draws: Vec::new(),
            sampled: SampledTextures::default(),
        }
    }

    pub(super) fn include_samples(&mut self, sampled: SampledTextures) {
        self.sampled.0 |= sampled.0;
    }

    pub(super) fn may_sample_texture(&self, id: u32) -> bool {
        self.sampled.0 & 1_u64.wrapping_shl(id) != 0
    }

    pub fn is_empty(&self) -> bool {
        self.clear_color.is_none()
            && self.clear_depth.is_none()
            && self.clear_stencil.is_none()
            && self.draws.is_empty()
    }
}

/// Replays a batch of recorded draws into a single `wgpu::RenderPass`, skipping redundant state
/// transitions between consecutive draws.
pub fn replay_recorded_draws(pass: &mut wgpu::RenderPass<'_>, draws: &[RecordedDraw]) {
    let mut last_pipeline: Option<*const wgpu::RenderPipeline> = None;
    let mut last_bg1: Option<*const wgpu::BindGroup> = None;
    let mut last_vp: Option<[f32; 6]> = None;
    let mut last_scissor: Option<[u32; 4]> = None;
    let mut last_blend: Option<[f32; 4]> = None;
    let mut last_stencil: Option<u32> = None;
    let mut previous: Option<&RecordedDraw> = None;

    for draw in draws {
        let pipe_ptr = Arc::as_ptr(&draw.pipeline);
        if last_pipeline != Some(pipe_ptr) {
            pass.set_pipeline(&draw.pipeline);
            last_pipeline = Some(pipe_ptr);
            previous = None;
        }
        if let Some(vp) = draw.viewport
            && last_vp != Some(vp)
        {
            pass.set_viewport(vp[0], vp[1], vp[2], vp[3], vp[4], vp[5]);
            last_vp = Some(vp);
        }
        if last_scissor != Some(draw.scissor) {
            pass.set_scissor_rect(
                draw.scissor[0],
                draw.scissor[1],
                draw.scissor[2],
                draw.scissor[3],
            );
            last_scissor = Some(draw.scissor);
        }
        if last_blend != Some(draw.blend_color) {
            pass.set_blend_constant(wgpu::Color {
                r: f64::from(draw.blend_color[0]),
                g: f64::from(draw.blend_color[1]),
                b: f64::from(draw.blend_color[2]),
                a: f64::from(draw.blend_color[3]),
            });
            last_blend = Some(draw.blend_color);
        }
        if last_stencil != Some(draw.stencil_ref) {
            pass.set_stencil_reference(draw.stencil_ref);
            last_stencil = Some(draw.stencil_ref);
        }
        if previous.is_none_or(|old| {
            old.uniform_offset != draw.uniform_offset || !Arc::ptr_eq(&old.bg0, &draw.bg0)
        }) {
            pass.set_bind_group(0, draw.bg0.as_ref(), &[draw.uniform_offset]);
        }
        if let Some(bg1) = &draw.bg1 {
            let bg1_ptr = Arc::as_ptr(bg1);
            if last_bg1 != Some(bg1_ptr) {
                pass.set_bind_group(1, bg1.as_ref(), &[]);
                last_bg1 = Some(bg1_ptr);
            }
        }
        // 只省略同一管线相邻命令中完全相同的绑定，绘制命令本身仍逐次提交。
        for (slot, binding) in draw.vbufs.iter().enumerate() {
            if previous.and_then(|old| old.vbufs.get(slot)) != Some(binding) {
                pass.set_vertex_buffer(slot as u32, binding.0.slice(binding.1..));
            }
        }
        match &draw.cmd {
            RecordedDrawCmd::Arrays { first, count } => {
                pass.draw(*first..*first + *count, 0..draw.instance_count);
            }
            RecordedDrawCmd::Indexed {
                buffer,
                format,
                byte_offset,
                count,
            } => {
                if !matches!(previous.map(|old| &old.cmd),
                    Some(RecordedDrawCmd::Indexed {
                        buffer: old_buf, format: old_fmt, byte_offset: old_offset, ..
                    }) if old_buf == buffer && old_fmt == format && old_offset == byte_offset)
                {
                    pass.set_index_buffer(buffer.slice(*byte_offset..), *format);
                }
                pass.draw_indexed(0..*count, 0, 0..draw.instance_count);
            }
        }
        previous = Some(draw);
    }
}
