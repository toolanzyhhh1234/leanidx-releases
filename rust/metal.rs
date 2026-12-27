//! Apple Silicon only. The shared buffer replaces the packed Vec and remains
//! readable by CPU workers even if the command queue stops working.
use half::f16;
use objc2::{
    rc::{autoreleasepool, Retained},
    runtime::ProtocolObject,
};
use objc2_foundation::NSString;
use objc2_metal::*;
use std::{
    mem::size_of_val,
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

const DIM: usize = 256;
// Mathlib splits into packages of roughly 13–18K rows. Keep a lower
// per-buffer floor and amortize submission over all eligible packages.
const MIN_ROWS: usize = 4_096;
const SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void leanidx_score(device const half *rows [[buffer(0)]],
                          constant float *query [[buffer(1)]],
                          device float *scores [[buffer(2)]],
                          constant uint &count [[buffer(3)]],
                          uint i [[thread_position_in_grid]]) {
    #pragma clang fp contract(off)
    if (i >= count) return;
    float sum = -0.0f;
    for (uint j = 0; j < 256; ++j) {
        sum += float(rows[i * 256 + j]) * query[j];
    }
    scores[i] = sum;
}
"#;

struct Context {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
}

impl Context {
    fn new() -> Option<Self> {
        let device = MTLCreateSystemDefaultDevice()?;
        let options = MTLCompileOptions::new();
        // Preserve the CPU reduction order and avoid fused multiply-add.
        #[allow(deprecated)]
        options.setFastMathEnabled(false);
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SOURCE), Some(&options))
            .inspect_err(|err| eprintln!("leanidx: Metal shader compilation failed: {err}"))
            .ok()?;
        let function = library.newFunctionWithName(&NSString::from_str("leanidx_score"))?;
        let pipeline = device
            .newComputePipelineStateWithFunction_error(&function)
            .ok()?;
        let queue = device.newCommandQueue()?;
        Some(Self {
            device,
            queue,
            pipeline,
        })
    }
}

pub struct Matrix {
    context: &'static Context,
    input: Retained<ProtocolObject<dyn MTLBuffer>>,
    rows: usize,
    failed: AtomicBool,
}

// SAFETY: the retained, shared-storage buffer is immutable after construction.
// Metal permits concurrent reads. Each dispatch owns its output and encoder.
// The public API never exposes a Metal handle or a mutable reference.
#[allow(unsafe_code)]
unsafe impl Send for Matrix {}
#[allow(unsafe_code)]
unsafe impl Sync for Matrix {}

impl Matrix {
    #[allow(unsafe_code)]
    pub fn upload(data: &[f16]) -> Option<Self> {
        if data.len() < MIN_ROWS * DIM
            || data.len() > u32::MAX as usize
            || !data.len().is_multiple_of(DIM)
        {
            return None;
        }
        static CONTEXT: OnceLock<Option<Context>> = OnceLock::new();
        autoreleasepool(|_| {
            let context = CONTEXT
                .get_or_init(|| {
                    let c = Context::new();
                    if c.is_none() {
                        eprintln!("leanidx: Metal unavailable, using CPU");
                    }
                    c
                })
                .as_ref()?;
            let bytes = size_of_val(data);
            if bytes > context.device.maxBufferLength() {
                return None;
            }
            // SAFETY: Metal copies exactly this nonempty FP16 slice before returning.
            let input = unsafe {
                context.device.newBufferWithBytes_length_options(
                    NonNull::from(&data[0]).cast(),
                    bytes,
                    MTLResourceOptions::StorageModeShared,
                )
            }?;
            Some(Self {
                context,
                input,
                rows: data.len() / DIM,
                failed: AtomicBool::new(false),
            })
        })
    }

    #[allow(unsafe_code)]
    pub fn packed(&self) -> &[f16] {
        // SAFETY: shared storage is CPU-accessible and aligned, was initialized
        // by copying these exact elements and is retained for this borrow.
        unsafe {
            std::slice::from_raw_parts(self.input.contents().cast().as_ptr(), self.rows * DIM)
        }
    }

    pub fn eligible(&self, visible: usize) -> bool {
        visible >= self.rows.div_ceil(8) && !self.failed.load(Ordering::Relaxed)
    }
}

// Submit all qualifying blocks in a single command buffer. Outputs are private
// to this call. An empty result always means score the entire query on CPU.
pub fn score(blocks: &[(usize, &Matrix)], total_blocks: usize, query: &[f32]) -> Vec<Vec<f32>> {
    let Ok(query) = <&[f32; DIM]>::try_from(query) else {
        return Vec::new();
    };
    if blocks.is_empty() {
        return Vec::new();
    }
    if let Some(scores) = autoreleasepool(|_| dispatch(blocks, total_blocks, query)) {
        return scores;
    }
    for (_, block) in blocks {
        block.failed.store(true, Ordering::Relaxed);
    }
    eprintln!("leanidx: Metal scoring failed, using CPU for affected blocks");
    Vec::new()
}

#[allow(unsafe_code)]
fn dispatch(
    blocks: &[(usize, &Matrix)],
    total_blocks: usize,
    query: &[f32; DIM],
) -> Option<Vec<Vec<f32>>> {
    // All matrices originate from the same process-wide device and pipeline.
    let ctx = blocks.first()?.1.context;
    let outputs = blocks
        .iter()
        .map(|(_, m)| {
            ctx.device.newBufferWithLength_options(
                m.rows * size_of::<f32>(),
                MTLResourceOptions::StorageModeShared,
            )
        })
        .collect::<Option<Vec<_>>>()?;
    let cmd = ctx.queue.commandBuffer()?;
    let enc = cmd.computeCommandEncoder()?;
    enc.setComputePipelineState(&ctx.pipeline);
    let size = |width| MTLSize {
        width,
        height: 1,
        depth: 1,
    };
    let width = ctx.pipeline.threadExecutionWidth();
    // SAFETY: setBytes copies exactly 256 floats to the shader's query slot.
    unsafe { enc.setBytes_length_atIndex(NonNull::from(query).cast(), size_of_val(query), 1) };
    for ((_, matrix), out) in blocks.iter().zip(&outputs) {
        let count = matrix.rows as u32;
        // SAFETY: bindings and element types match SOURCE. The row limit is
        // copied immediately, and buffers are retained through completion.
        // Each dispatch writes its own output and guards the last threadgroup.
        unsafe {
            enc.setBuffer_offset_atIndex(Some(&matrix.input), 0, 0);
            enc.setBuffer_offset_atIndex(Some(out), 0, 2);
            enc.setBytes_length_atIndex(NonNull::from(&count).cast(), size_of_val(&count), 3);
        }
        enc.dispatchThreadgroups_threadsPerThreadgroup(
            size(matrix.rows.div_ceil(width)),
            size(width),
        );
    }
    enc.endEncoding();
    cmd.commit();
    cmd.waitUntilCompleted();
    if cmd.status() != MTLCommandBufferStatus::Completed {
        return None;
    }
    let mut result = vec![Vec::new(); total_blocks];
    for ((index, matrix), out) in blocks.iter().zip(&outputs) {
        // SAFETY: completion synchronizes the shared output. The kernel wrote
        // one f32 per row and no other dispatch can access this allocation.
        let scores: &[f32] =
            unsafe { std::slice::from_raw_parts(out.contents().cast().as_ptr(), matrix.rows) };
        if !scores.iter().all(|s| s.is_finite()) {
            return None;
        }
        result[*index] = scores.to_vec();
    }
    Some(result)
}
