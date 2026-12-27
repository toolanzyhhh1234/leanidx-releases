//! Optional NVIDIA driver backend. No toolkit, CUDA runtime or model dependency.
//! The driver JIT-compiles the embedded PTX locally. A private context and its
//! output scratch live only while readers retain one or more uploaded blocks.
use half::f16;
use libloading::Library;
use std::{
    ffi::c_void,
    mem::size_of_val,
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
};

const DIM: usize = 256;
const MIN_ROWS: usize = 4096;
const TILE: usize = 32;
const BATCH: usize = 128;

// Adjacent lanes load adjacent halves from a transposed 32-row tile. Each
// thread sums one row in CPU order. Explicit .rn forbids FMA contraction.
// Block descriptors and query are passed by value, within 4 KiB even on
// older drivers. Grid y selects a descriptor, grid x covers its rows.
const PTX: &std::ffi::CStr = c"
.version 6.4
.target sm_52
.address_size 64
.visible .entry score(
    .param .align 8 .b8 blocks[2048],
    .param .align 4 .b8 query[1024],
    .param .u64 output
) {
    .reg .pred done;
    .reg .u32 i, j, n, base, t, lane;
    .reg .u64 src, dst, offset;
    .reg .b16 h;
    .reg .f32 acc, x, q;
    mov.u32 t, %ctaid.y;
    shl.b32 t, t, 4;
    mov.u32 n, blocks;
    add.u32 t, t, n;
    ld.param.u64 src, [t];
    ld.param.u32 n, [t+8];
    ld.param.u32 base, [t+12];
    mov.u32 i, %ctaid.x;
    mov.u32 t, %ntid.x;
    mov.u32 lane, %tid.x;
    mad.lo.u32 i, i, t, lane;
    setp.ge.u32 done, i, n;
    @done ret;

    shr.u32 t, i, 5;
    and.b32 lane, i, 31;
    mad.lo.u32 t, t, 8192, lane;
    mul.wide.u32 offset, t, 2;
    add.u64 src, src, offset;
    mov.f32 acc, 0f80000000;
    mov.u32 j, query;
    add.u32 n, j, 1024;
next:
    ld.global.b16 h, [src];
    ld.param.f32 q, [j];
    cvt.f32.f16 x, h;
    mul.rn.f32 x, x, q;
    add.rn.f32 acc, acc, x;
    add.u64 src, src, 64;
    add.u32 j, j, 4;
    setp.lt.u32 done, j, n;
    @done bra next;

    add.u32 i, i, base;
    mul.wide.u32 offset, i, 4;
    ld.param.u64 dst, [output];
    add.u64 dst, dst, offset;
    st.global.f32 [dst], acc;
    ret;
}
";

type Handle = *mut c_void;
type Ptr = u64;
type Result<T> = std::result::Result<T, i32>;

fn check(status: i32) -> Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(status)
    }
}

// Signatures from cuda.h, using the 64-bit size_t / CUdeviceptr ABI.
// The library stays loaded for the lifetime of every copied function pointer.
macro_rules! driver {
    ($($field:ident: $symbol:ident($($arg:ty),*)),* $(,)?) => {
        struct Driver {
            _lib: Library,
            $($field: unsafe extern "system" fn($($arg),*) -> i32,)*
        }
        impl Driver {
            #[allow(unsafe_code)]
            fn load() -> Option<Self> {
                // SAFETY: only load the system driver, never an index-supplied path.
                unsafe {
                    #[cfg(windows)]
                    let lib: Library = {
                        use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_SYSTEM32};
                        Library::load_with_flags("nvcuda.dll", LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?.into()
                    };
                    #[cfg(target_os = "linux")]
                    let lib = Library::new("libcuda.so.1").ok()?;
                    Some(Self {
                        $($field: *lib.get(stringify!($symbol).as_bytes()).ok()?,)*
                        _lib: lib,
                    })
                }
            }
        }
    };
}
driver! {
    init: cuInit(u32),
    device: cuDeviceGet(*mut i32, i32),
    create: cuCtxCreate_v2(*mut Handle, u32, i32),
    destroy: cuCtxDestroy_v2(Handle),
    push: cuCtxPushCurrent_v2(Handle),
    pop: cuCtxPopCurrent_v2(*mut Handle),
    module: cuModuleLoadData(*mut Handle, *const c_void),
    function: cuModuleGetFunction(*mut Handle, Handle, *const i8),
    alloc: cuMemAlloc_v2(*mut Ptr, usize),
    free: cuMemFree_v2(Ptr),
    upload: cuMemcpyHtoD_v2(Ptr, *const c_void, usize),
    read: cuMemcpyDtoH_v2(*mut c_void, Ptr, usize),
    launch: cuLaunchKernel(Handle, u32, u32, u32, u32, u32, u32, u32, Handle, *mut Handle, *mut Handle),
}

struct Context {
    api: &'static Driver,
    handle: Handle,
    kernel: Handle,
    output: Mutex<(Ptr, usize)>,
}

// SAFETY: CUDA permits a context on multiple threads. Each call pushes and
// restores the caller's current context. Only the mutex owner uses scratch.
#[allow(unsafe_code)]
unsafe impl Send for Context {}
#[allow(unsafe_code)]
unsafe impl Sync for Context {}

struct Current(&'static Driver);
impl Drop for Current {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: this guard is scoped to one successful push or create.
        unsafe {
            (self.0.pop)(&mut null_mut());
        }
    }
}

impl Drop for Context {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: last owner. Destroy also releases the module and scratch.
        unsafe {
            (self.api.destroy)(self.handle);
        }
    }
}

impl Context {
    fn shared() -> Option<Arc<Self>> {
        static DRIVER: OnceLock<Option<Driver>> = OnceLock::new();
        static CACHE: Mutex<Option<Weak<Context>>> = Mutex::new(Some(Weak::new()));
        let mut cache = CACHE.lock().ok()?;
        if let Some(ctx) = cache.as_ref()?.upgrade() {
            return Some(ctx);
        }
        let ctx = DRIVER
            .get_or_init(Driver::load)
            .as_ref()
            .and_then(|api| {
                Self::new(api)
                    .inspect_err(|e| eprintln!("leanidx: CUDA initialization error {e}"))
                    .ok()
            })
            .map(Arc::new);
        if ctx.is_none() {
            eprintln!("leanidx: CUDA unavailable, using CPU");
        }
        *cache = ctx.as_ref().map(Arc::downgrade);
        ctx
    }

    #[allow(unsafe_code)]
    fn new(api: &'static Driver) -> Result<Self> {
        let mut device = 0;
        let mut handle = null_mut();
        let mut module = null_mut();
        // SAFETY: writable local handles, static NUL-terminated PTX and name.
        // Create pushes the new context. Pop before destroying on any error.
        unsafe {
            check((api.init)(0))?;
            check((api.device)(&mut device, 0))?;
            check((api.create)(&mut handle, 0, device))?;
            let mut ctx = Self {
                api,
                handle,
                kernel: null_mut(),
                output: Mutex::new((0, 0)),
            };
            let _current = Current(api);
            check((api.module)(&mut module, PTX.as_ptr().cast()))?;
            check((api.function)(&mut ctx.kernel, module, c"score".as_ptr()))?;
            Ok(ctx)
        }
    }

    #[allow(unsafe_code)]
    fn enter(&self) -> Result<Current> {
        // SAFETY: caller retains this context until the guard drops.
        unsafe {
            check((self.api.push)(self.handle))?;
        }
        Ok(Current(self.api))
    }
}

pub struct Matrix {
    ctx: Arc<Context>,
    input: Ptr,
    packed: Vec<f16>,
    failed: AtomicBool,
}

impl Drop for Matrix {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        if let Ok(_current) = self.ctx.enter() {
            // SAFETY: unique allocation, no dispatch can still borrow it.
            unsafe {
                (self.ctx.api.free)(self.input);
            }
        }
    }
}

impl Matrix {
    pub fn upload(packed: Vec<f16>) -> std::result::Result<Self, Vec<f16>> {
        if packed.len() < MIN_ROWS * DIM
            || !packed.len().is_multiple_of(DIM)
            || packed.len() > u32::MAX as usize
        {
            return Err(packed);
        }
        let Some(ctx) = Context::shared() else {
            return Err(packed);
        };
        match Self::copy(&ctx, &packed) {
            Ok(input) => Ok(Self {
                ctx,
                input,
                packed,
                failed: AtomicBool::new(false),
            }),
            Err(e) => {
                eprintln!("leanidx: CUDA upload error {e}, using CPU for block");
                Err(packed)
            }
        }
    }

    #[allow(unsafe_code)]
    fn copy(ctx: &Context, data: &[f16]) -> Result<Ptr> {
        let mut tiled = Vec::new();
        let len = data.len().next_multiple_of(TILE * DIM);
        tiled.try_reserve_exact(len).map_err(|_| -1)?;
        tiled.resize(len, f16::ZERO);
        for (src, dst) in data.chunks(TILE * DIM).zip(tiled.chunks_mut(TILE * DIM)) {
            for (lane, row) in src.chunks_exact(DIM).enumerate() {
                for (j, &value) in row.iter().enumerate() {
                    dst[j * TILE + lane] = value;
                }
            }
        }
        let _current = ctx.enter()?;
        let mut ptr = 0;
        let bytes = size_of_val(tiled.as_slice());
        // SAFETY: synchronous host copy of exactly the allocated byte count.
        unsafe {
            check((ctx.api.alloc)(&mut ptr, bytes))?;
            if let Err(e) = check((ctx.api.upload)(ptr, tiled.as_ptr().cast(), bytes)) {
                (ctx.api.free)(ptr);
                return Err(e);
            }
        }
        Ok(ptr)
    }

    pub fn packed(&self) -> &[f16] {
        &self.packed
    }

    pub fn eligible(&self, visible: usize) -> bool {
        visible >= (self.packed.len() / DIM).div_ceil(8) && !self.failed.load(Ordering::Relaxed)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Block {
    input: Ptr,
    rows: u32,
    offset: u32,
}

// The driver copies the full parameter sizes declared in PTX, even for
// partial batches. Keep the Rust buffers and the tile layout in sync.
const _: () = {
    assert!(size_of::<[Block; BATCH]>() == 2048 && BATCH == 128);
    assert!(TILE == 32 && DIM == 256);
};

pub fn score(blocks: &[(usize, &Matrix)], total: usize, query: &[f32]) -> Vec<Vec<f32>> {
    let Ok(query) = <&[f32; DIM]>::try_from(query) else {
        return Vec::new();
    };
    let mut scores = vec![Vec::new(); total];
    for batch in blocks.chunks(BATCH) {
        if let Err(e) = dispatch(batch, query, &mut scores) {
            for (_, m) in blocks {
                m.failed.store(true, Ordering::Relaxed);
            }
            eprintln!("leanidx: CUDA scoring failed ({e}), using CPU for affected blocks");
            return Vec::new();
        }
    }
    scores
}

#[allow(unsafe_code)]
fn dispatch(batch: &[(usize, &Matrix)], query: &[f32; DIM], scores: &mut [Vec<f32>]) -> Result<()> {
    let ctx = &batch[0].1.ctx;
    let mut table = [Block::default(); BATCH];
    let mut count = 0;
    let mut width = 0;
    for (entry, (_, m)) in table.iter_mut().zip(batch) {
        let rows = (m.packed.len() / DIM) as u32;
        *entry = Block {
            input: m.input,
            rows,
            offset: count,
        };
        count += rows;
        width = width.max(rows);
    }
    let mut host = vec![0f32; count as usize];
    let bytes = size_of_val(host.as_slice());
    let _current = ctx.enter()?;
    let mut scratch = ctx.output.lock().map_err(|_| -1)?;
    let api = ctx.api;
    // SAFETY: each nonempty batch holds at most 128 matrices from the same
    // context. Sizes are bounded to <2^24 rows each. The PTX guards tails,
    // and writes disjoint slices of scratch. Kernel arguments are copied
    // at launch and the default-stream DtoH waits for completion.
    unsafe {
        if scratch.1 < bytes {
            if scratch.0 != 0 {
                check((api.free)(scratch.0))?;
                *scratch = (0, 0);
            }
            let mut ptr = 0;
            check((api.alloc)(&mut ptr, bytes))?;
            *scratch = (ptr, bytes);
        }
        let mut args = [
            table.as_mut_ptr().cast(),
            query.as_ptr().cast_mut().cast(),
            (&mut scratch.0 as *mut Ptr).cast(),
        ];
        check((api.launch)(
            ctx.kernel,
            width.div_ceil(128),
            batch.len() as u32,
            1,
            128,
            1,
            1,
            0,
            null_mut(),
            args.as_mut_ptr(),
            null_mut(),
        ))?;
        check((api.read)(host.as_mut_ptr().cast(), scratch.0, bytes))?;
    }
    drop(scratch);
    if !host.iter().all(|x| x.is_finite()) {
        return Err(-2);
    }
    for (entry, (id, _)) in table.iter().zip(batch) {
        scores[*id] = host[entry.offset as usize..(entry.offset + entry.rows) as usize].to_vec();
    }
    Ok(())
}

#[test]
#[ignore = "requires a real CUDA device"]
fn concurrent_batches() {
    // Reuse one input to exercise descriptor limits without allocating 129
    // matrices. Concurrent requests must never see one another's scores.
    let matrix = Matrix::upload(vec![f16::ONE; MIN_ROWS * DIM]).ok().unwrap();
    let blocks: Vec<_> = (0..=BATCH).map(|i| (i, &matrix)).collect();
    std::thread::scope(|scope| {
        for v in [1., 2., -1., -2.] {
            let jobs = &blocks;
            scope.spawn(move || {
                let scores = score(jobs, jobs.len(), &[v; DIM]);
                assert_eq!(scores.len(), BATCH + 1);
                for s in scores {
                    assert_eq!(s.len(), MIN_ROWS);
                    assert!(s.iter().all(|&x| x == v * DIM as f32));
                }
            });
        }
    });
}
