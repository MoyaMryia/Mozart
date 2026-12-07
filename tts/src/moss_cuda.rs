//! MOSS-TTS-Nano CUDA 推理核心：动态加载 `libcudart.so`，以设备常驻紧凑 KV、
//! `IoBinding` 与可选 CUDA Graph 驱动 prefill / decode / frame 三图（协议与
//! `tools/model/moss_probe/moss_cuda_pipeline.py` 逐项对齐）。
//!
//! 本模块不引入编译期 CUDA SDK 依赖；无 CUDA 环境的 x86_64 主机可正常编译与单测，
//! 仅在 `provider = "cuda"` 路径按需动态打开 `libcudart.so` 并执行。

use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::{self, NonNull};
use std::sync::OnceLock;

use ort::execution_providers::cuda::CuDNNConvAlgorithmSearch;
use ort::execution_providers::{ArenaExtendStrategy, CUDAExecutionProvider};
use ort::io_binding::IoBinding;
use ort::logging::LogLevel;
use ort::memory::{AllocationDevice, AllocatorType, MemoryInfo, MemoryType};
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::tensor::TensorElementType;
use ort::value::DynValue;
use ort::AsPointer;

use crate::moss::{inspect_kv_spec, verify_compact_kv_metadata, KvDtype, Meta, MAX_FRAMES};
use crate::state::Abort;

const CUDA_MEMCPY_HOST_TO_DEVICE: c_int = 1;
const CUDA_MEMCPY_DEVICE_TO_HOST: c_int = 2;
const CUDA_MEMCPY_DEVICE_TO_DEVICE: c_int = 3;

const CUDART_CANDIDATES: &[&[u8]] = &[
    b"libcudart.so\0",
    b"libcudart.so.12\0",
    b"libcudart.so.13\0",
    b"/usr/local/cuda/lib64/libcudart.so\0",
];

type FnCudaMalloc = unsafe extern "C" fn(*mut *mut c_void, usize) -> c_int;
type FnCudaFree = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnCudaMemset = unsafe extern "C" fn(*mut c_void, c_int, usize) -> c_int;
type FnCudaMemcpy = unsafe extern "C" fn(*mut c_void, *const c_void, usize, c_int) -> c_int;
type FnCudaMemcpy2D =
    unsafe extern "C" fn(*mut c_void, usize, *const c_void, usize, usize, usize, c_int) -> c_int;
type FnCudaStreamCreate = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type FnCudaStreamDestroy = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnCudaDeviceSynchronize = unsafe extern "C" fn() -> c_int;
type FnCudaGetErrorString = unsafe extern "C" fn(c_int) -> *const c_char;

/// 动态加载的 CUDA Runtime C API 句柄（进程级常驻，`RTLD_NODELETE` 避免卸载破坏 ORT CUDA 上下文）。
pub(crate) struct CudaRt {
    malloc: FnCudaMalloc,
    free: FnCudaFree,
    memset: FnCudaMemset,
    memcpy: FnCudaMemcpy,
    memcpy_2d: FnCudaMemcpy2D,
    stream_create: FnCudaStreamCreate,
    stream_destroy: FnCudaStreamDestroy,
    device_sync: FnCudaDeviceSynchronize,
    error_string: FnCudaGetErrorString,
}

// SAFETY: CUDA runtime C 函数指针线程安全。
unsafe impl Send for CudaRt {}
unsafe impl Sync for CudaRt {}

static CUDA_RT: OnceLock<Result<CudaRt, String>> = OnceLock::new();

impl CudaRt {
    pub(crate) fn load() -> Result<&'static Self, String> {
        CUDA_RT
            .get_or_init(Self::load_inner)
            .as_ref()
            .map_err(Clone::clone)
    }

    fn load_inner() -> Result<Self, String> {
        let mut handle = ptr::null_mut();
        for candidate in CUDART_CANDIDATES {
            // SAFETY: candidate 以 NUL 结尾；RTLD_NODELETE 防止卸载影响 ORT CUDA 上下文。
            let h = unsafe {
                libc::dlopen(
                    candidate.as_ptr().cast(),
                    libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
                )
            };
            if !h.is_null() {
                handle = h;
                break;
            }
        }
        if handle.is_null() {
            return Err("加载 libcudart.so 失败（未找到 CUDA 运行时）".to_string());
        }
        unsafe {
            Ok(Self {
                malloc: load_sym(handle, b"cudaMalloc\0")?,
                free: load_sym(handle, b"cudaFree\0")?,
                memset: load_sym(handle, b"cudaMemset\0")?,
                memcpy: load_sym(handle, b"cudaMemcpy\0")?,
                memcpy_2d: load_sym(handle, b"cudaMemcpy2D\0")?,
                stream_create: load_sym(handle, b"cudaStreamCreate\0")?,
                stream_destroy: load_sym(handle, b"cudaStreamDestroy\0")?,
                device_sync: load_sym(handle, b"cudaDeviceSynchronize\0")?,
                error_string: load_sym(handle, b"cudaGetErrorString\0")?,
            })
        }
    }

    fn check(&self, code: c_int, op: &str) -> Result<(), String> {
        if code == 0 {
            return Ok(());
        }
        // SAFETY: cudaGetErrorString 返回静态只读 C 字符串。
        let msg = unsafe {
            let ptr = (self.error_string)(code);
            if ptr.is_null() {
                "unknown".to_string()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        };
        Err(format!("CUDA {op}：{msg} (code={code})"))
    }

    /// SAFETY: 调用方保证 `dst`、`src` 均为有效 CUDA 设备指针且各自至少覆盖 `bytes` 字节。
    unsafe fn copy_d2d(
        &self,
        dst: *mut c_void,
        src: *const c_void,
        bytes: usize,
    ) -> Result<(), String> {
        let code = unsafe { (self.memcpy)(dst, src, bytes, CUDA_MEMCPY_DEVICE_TO_DEVICE) };
        self.check(code, "cudaMemcpy(D2D)")
    }

    /// SAFETY: 调用方保证 `dst`/`src` 在 `height` 行、跨距 `dpitch`/`spitch`、行宽 `width` 内均位于已分配设备缓冲。
    unsafe fn copy_2d_d2d(
        &self,
        dst: *mut c_void,
        dpitch: usize,
        src: *const c_void,
        spitch: usize,
        width: usize,
        height: usize,
    ) -> Result<(), String> {
        let code = unsafe {
            (self.memcpy_2d)(
                dst,
                dpitch,
                src,
                spitch,
                width,
                height,
                CUDA_MEMCPY_DEVICE_TO_DEVICE,
            )
        };
        self.check(code, "cudaMemcpy2D(D2D)")
    }

    fn device_sync(&self) -> Result<(), String> {
        // SAFETY: 同步当前设备的 CUDA 流。
        let code = unsafe { (self.device_sync)() };
        self.check(code, "cudaDeviceSynchronize")
    }
}

unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &[u8]) -> Result<T, String> {
    let ptr = unsafe { libc::dlsym(handle, name.as_ptr().cast()) };
    if ptr.is_null() {
        let label = CStr::from_bytes_with_nul(name)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "?".to_string());
        return Err(format!("libcudart 缺少符号 {label}"));
    }
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
}

struct CudaStream {
    rt: &'static CudaRt,
    ptr: *mut c_void,
}

// SAFETY: CUDA stream 句柄可跨线程转移所有权。
unsafe impl Send for CudaStream {}

impl CudaStream {
    fn create(rt: &'static CudaRt) -> Result<Self, String> {
        let mut ptr = ptr::null_mut();
        // SAFETY: 创建标准阻塞 CUDA 流（与默认流上的 cudaMemcpy/cudaMemcpy2D 隐式有序，且支持图捕获）。
        let code = unsafe { (rt.stream_create)(&mut ptr) };
        rt.check(code, "cudaStreamCreate")?;
        Ok(Self { rt, ptr })
    }

    fn ptr(&self) -> *mut c_void {
        self.ptr
    }
}

impl Drop for CudaStream {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: stream 有效且在此结构声明顺序中晚于依赖它的 ORT Session 释放。
            let _ = unsafe { (self.rt.stream_destroy)(self.ptr) };
            self.ptr = ptr::null_mut();
        }
    }
}

struct CudaBuffer {
    rt: &'static CudaRt,
    ptr: *mut c_void,
    bytes: usize,
}

// SAFETY: CUDA 设备指针可跨线程转移所有权。
unsafe impl Send for CudaBuffer {}

impl CudaBuffer {
    fn alloc(rt: &'static CudaRt, bytes: usize) -> Result<Self, String> {
        if bytes == 0 {
            return Err("CUDA 缓冲大小不得为零".to_string());
        }
        let mut ptr = ptr::null_mut();
        // SAFETY: 分配设备内存并清零。
        let code = unsafe { (rt.malloc)(&mut ptr, bytes) };
        rt.check(code, "cudaMalloc")?;
        let buf = Self { rt, ptr, bytes };
        let zcode = unsafe { (rt.memset)(buf.ptr, 0, buf.bytes) };
        rt.check(zcode, "cudaMemset")?;
        Ok(buf)
    }

    fn ptr(&self) -> *mut c_void {
        self.ptr
    }

    fn ptr_at(&self, offset: usize, span: usize) -> Result<*mut c_void, String> {
        let end = offset
            .checked_add(span)
            .ok_or_else(|| "CUDA 缓冲偏移溢出".to_string())?;
        if end > self.bytes {
            return Err(format!(
                "CUDA 缓冲切片越界：offset={offset} span={span} > bytes={}",
                self.bytes
            ));
        }
        // SAFETY: offset + span <= self.bytes。
        Ok(unsafe { self.ptr.cast::<u8>().add(offset).cast() })
    }

    /// 校验完整 2D 跨距区间 `offset + (height - 1) * pitch + width <= self.bytes` 并返回起点指针。
    fn ptr_at_2d(
        &self,
        offset: usize,
        pitch: usize,
        width: usize,
        height: usize,
    ) -> Result<*mut c_void, String> {
        let tail = height
            .checked_sub(1)
            .and_then(|rows| rows.checked_mul(pitch))
            .and_then(|span| span.checked_add(width))
            .ok_or_else(|| "CUDA 2D 缓冲区间溢出".to_string())?;
        self.ptr_at(offset, tail)
    }

    fn upload<T>(&self, src: &[T]) -> Result<(), String> {
        let bytes = std::mem::size_of_val(src);
        if bytes != self.bytes {
            return Err(format!(
                "CUDA upload 字节数不匹配：src={bytes} != dst={}",
                self.bytes
            ));
        }
        // SAFETY: src 有效且长度与 self.bytes 一致。
        let code = unsafe {
            (self.rt.memcpy)(
                self.ptr,
                src.as_ptr().cast(),
                bytes,
                CUDA_MEMCPY_HOST_TO_DEVICE,
            )
        };
        self.rt.check(code, "cudaMemcpy(H2D)")
    }

    fn download<T>(&self, dst: &mut [T]) -> Result<(), String> {
        let bytes = std::mem::size_of_val(dst);
        if bytes != self.bytes {
            return Err(format!(
                "CUDA download 字节数不匹配：dst={bytes} != src={}",
                self.bytes
            ));
        }
        // SAFETY: dst 有效且长度与 self.bytes 一致。
        let code = unsafe {
            (self.rt.memcpy)(
                dst.as_mut_ptr().cast(),
                self.ptr,
                bytes,
                CUDA_MEMCPY_DEVICE_TO_HOST,
            )
        };
        self.rt.check(code, "cudaMemcpy(D2H)")
    }
}

impl Drop for CudaBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: 晚于引用此指针的所有 IoBinding/Session 释放。
            let _ = unsafe { (self.rt.free)(self.ptr) };
            self.ptr = ptr::null_mut();
        }
    }
}

fn check_ort_status(status: ort::sys::OrtStatusPtr, op: &str) -> Result<(), String> {
    if status.0.is_null() {
        return Ok(());
    }
    let api = ort::api();
    // SAFETY: status 非空时由 ORT 分配，读取消息后立即 ReleaseStatus。
    let msg = unsafe {
        let raw = (api.GetErrorMessage)(status.0);
        let text = if raw.is_null() {
            "unknown".to_string()
        } else {
            CStr::from_ptr(raw).to_string_lossy().into_owned()
        };
        (api.ReleaseStatus)(status.0);
        text
    };
    Err(format!("ORT {op}：{msg}"))
}

/// 用外部 CUDA 设备指针构造不拥有设备内存的 `DynValue`（仅释放 OrtValue 壳）。
///
/// SAFETY: `dev_ptr` 必须指向至少 `byte_len` 字节的有效 CUDA 内存，且寿命长于绑定它的 `IoBinding`。
unsafe fn wrap_cuda_tensor(
    mem_info: &MemoryInfo,
    dev_ptr: *mut c_void,
    byte_len: usize,
    shape: &[i64],
    elem_type: TensorElementType,
) -> Result<DynValue, String> {
    let mut val_ptr: *mut ort::sys::OrtValue = ptr::null_mut();
    let status = unsafe {
        (ort::api().CreateTensorWithDataAsOrtValue)(
            mem_info.ptr(),
            dev_ptr,
            byte_len,
            shape.as_ptr(),
            shape.len(),
            elem_type.into(),
            &mut val_ptr,
        )
    };
    check_ort_status(status, "CreateTensorWithDataAsOrtValue")?;
    let nn = NonNull::new(val_ptr)
        .ok_or_else(|| "ORT CreateTensorWithDataAsOrtValue 返回空指针".to_string())?;
    Ok(unsafe { DynValue::from_ptr(nn, None) })
}

/// 直接触发已绑定的 IoBinding，不每步分配 `SessionOutputs`。
fn run_binding_raw(session: &Session, binding: &IoBinding, name: &str) -> Result<(), String> {
    let status = unsafe {
        (ort::api().RunWithBinding)(session.ptr().cast_mut(), ptr::null(), binding.ptr())
    };
    check_ort_status(status, name)
}

struct CudaEpOptionsGuard(*mut ort::sys::OrtCUDAProviderOptionsV2);

impl Drop for CudaEpOptionsGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 由 CreateCUDAProviderOptions 分配。
            unsafe { (ort::api().ReleaseCUDAProviderOptions)(self.0) };
            self.0 = ptr::null_mut();
        }
    }
}

/// 通过 ORT C API 注册 CUDA EP，并用 `UpdateCUDAProviderOptionsWithValue` 传入原始
/// `cudaStream_t` 指针（`ort` rc.10 的 `with_compute_stream` 走字符串表不会生效，导致落回
/// 不可捕获的默认流 0）。
fn append_cuda_ep_with_stream(
    builder: &mut ort::session::builder::SessionBuilder,
    stream: &CudaStream,
    capture: bool,
) -> Result<(), String> {
    let api = ort::api();
    let mut raw: *mut ort::sys::OrtCUDAProviderOptionsV2 = ptr::null_mut();
    check_ort_status(
        unsafe { (api.CreateCUDAProviderOptions)(&mut raw) },
        "CreateCUDAProviderOptions",
    )?;
    let guard = CudaEpOptionsGuard(raw);
    let keys = [
        c"device_id".as_ptr(),
        c"arena_extend_strategy".as_ptr(),
        c"enable_cuda_graph".as_ptr(),
    ];
    let values = [
        c"0".as_ptr(),
        c"kSameAsRequested".as_ptr(),
        if capture { c"1".as_ptr() } else { c"0".as_ptr() },
    ];
    check_ort_status(
        unsafe { (api.UpdateCUDAProviderOptions)(guard.0, keys.as_ptr(), values.as_ptr(), keys.len()) },
        "UpdateCUDAProviderOptions",
    )?;
    check_ort_status(
        unsafe {
            (api.UpdateCUDAProviderOptionsWithValue)(
                guard.0,
                c"user_compute_stream".as_ptr(),
                stream.ptr(),
            )
        },
        "UpdateCUDAProviderOptionsWithValue(user_compute_stream)",
    )?;
    check_ort_status(
        unsafe { (api.SessionOptionsAppendExecutionProvider_CUDA_V2)(builder.ptr_mut(), guard.0) },
        "SessionOptionsAppendExecutionProvider_CUDA_V2",
    )
}

fn open_cuda_session(
    path: &std::path::Path,
    stream: &CudaStream,
    capture: bool,
) -> Result<Session, String> {
    let mut builder = Session::builder()
        .and_then(|b| b.with_optimization_level(GraphOptimizationLevel::Level3))
        .and_then(|b| b.with_intra_threads(1))
        .and_then(|b| b.with_log_level(LogLevel::Error))
        .and_then(|b| b.with_config_entry("session.disable_cpu_ep_fallback", "1"))
        .and_then(|b| b.with_config_entry("session.enable_mem_pattern", "0"))
        .map_err(|err| format!("CUDA SessionBuilder {}：{err}", path.display()))?;
    append_cuda_ep_with_stream(&mut builder, stream, capture)
        .map_err(|err| format!("CUDA EP {}：{err}", path.display()))?;
    builder
        .commit_from_file(path.display().to_string())
        .map_err(|err| format!("CUDA 加载 {}：{err}", path.display()))
}

/// 以保守 cuDNN 工作区在 CUDA 上加载 `codec_decode_step.onnx`（兼容静态 5 帧因果窗与旧 1 帧图）。
pub(crate) fn open_cuda_codec_session(path: &std::path::Path) -> Result<Session, String> {
    let ep = CUDAExecutionProvider::default()
        .with_device_id(0)
        .with_arena_extend_strategy(ArenaExtendStrategy::SameAsRequested)
        .with_conv_algorithm_search(CuDNNConvAlgorithmSearch::Default)
        .with_conv_max_workspace(false)
        .build()
        .error_on_failure();
    Session::builder()
        .and_then(|b| b.with_optimization_level(GraphOptimizationLevel::Level3))
        .and_then(|b| b.with_intra_threads(1))
        .and_then(|b| b.with_log_level(LogLevel::Error))
        .and_then(|b| b.with_config_entry("session.enable_mem_pattern", "0"))
        .and_then(|b| b.with_execution_providers([ep]))
        .and_then(|b| b.commit_from_file(path.display().to_string()))
        .map_err(|err| format!("CUDA 加载 {}：{err}", path.display()))
}

/// 三图 CUDA 管线 + 设备常驻紧凑 KV。
///
/// 析构顺序不变量：`Drop::drop` 先同步排空设备流，再按字段声明顺序释放：
/// 1. `*_io` 最先释放（释放引用设备指针的 `OrtValue` 壳）；
/// 2. `prefill / decode / frame` 次之释放（销毁 CUDA Graph 与 ORT Session）；
/// 3. 所有 `CudaBuffer` 再次释放（调用 `cudaFree`）；
/// 4. `_stream` 最后释放（调用 `cudaStreamDestroy`）。
pub(crate) struct CudaCore {
    prefill_io: IoBinding,
    decode_io: IoBinding,
    frame_io: IoBinding,

    prefill: Session,
    decode: Session,
    frame: Session,

    past: CudaBuffer,
    present: CudaBuffer,
    pre_input_ids: CudaBuffer,
    pre_mask: CudaBuffer,
    pre_hidden: CudaBuffer,
    dec_input_ids: CudaBuffer,
    dec_valid: CudaBuffer,
    dec_hidden: CudaBuffer,
    frm_hidden: CudaBuffer,
    frm_rep_mask: CudaBuffer,
    frm_asst_u: CudaBuffer,
    frm_audio_u: CudaBuffer,
    frm_cont: CudaBuffer,
    frm_tokens: CudaBuffer,

    _stream: CudaStream,
    rt: &'static CudaRt,

    lanes: usize,
    capacity: usize,
    prefill_seq: usize,
    stride: usize,
    hidden_bytes: usize,
    row_width: usize,
    n_vq: usize,
    codebook_size: usize,
    audio_assistant_slot: i32,
    /// 复用主机侧临时缓冲，避免每帧分配。
    host_rep_mask: Vec<i32>,
    host_dec_row: Vec<i32>,
    host_audio_u: Vec<f32>,
    host_tokens: Vec<i32>,
}

impl Drop for CudaCore {
    fn drop(&mut self) {
        // 先排空流上的异步 CUDA 任务，确保后续释放 Session/CudaBuffer/CudaStream 时无在途访问。
        let _ = self.rt.device_sync();
    }
}

impl CudaCore {
    pub(crate) fn load(dir: &std::path::Path, meta: &Meta) -> Result<Self, String> {
        let rt = CudaRt::load()?;
        let stream = CudaStream::create(rt)?;
        let capture = std::env::var("MOSS_CUDA_GRAPH")
            .map(|v| v == "1")
            .unwrap_or(true);

        let prefill = open_cuda_session(&dir.join("prefill.onnx"), &stream, false)?;
        let decode = open_cuda_session(&dir.join("decode.onnx"), &stream, capture)?;
        let frame =
            open_cuda_session(&dir.join("local_fixed_sampled_frame.onnx"), &stream, capture)?;

        verify_compact_kv_metadata(&decode)?;
        let spec = inspect_kv_spec(&prefill, &decode, meta)?;

        let elem_type = match spec.dtype {
            KvDtype::F16 => TensorElementType::Float16,
            KvDtype::F32 => TensorElementType::Float32,
        };
        let lanes = spec.layers * 2;
        let stride = spec.heads * spec.head_dim * spec.dtype.byte_size();
        let past = CudaBuffer::alloc(rt, lanes * spec.capacity * stride)?;
        let present = CudaBuffer::alloc(rt, lanes * (spec.capacity + 1) * stride)?;

        let pre_input_ids = CudaBuffer::alloc(rt, spec.prefill_seq * meta.row_width * 4)?;
        let pre_mask = CudaBuffer::alloc(rt, spec.prefill_seq * 4)?;
        let pre_hidden = CudaBuffer::alloc(rt, spec.prefill_seq * meta.hidden_size * 4)?;

        let dec_input_ids = CudaBuffer::alloc(rt, meta.row_width * 4)?;
        let dec_valid = CudaBuffer::alloc(rt, 4)?;
        let dec_hidden = CudaBuffer::alloc(rt, meta.hidden_size * 4)?;

        let frm_hidden = CudaBuffer::alloc(rt, meta.hidden_size * 4)?;
        let frm_rep_mask = CudaBuffer::alloc(rt, meta.n_vq * meta.audio_codebook_size * 4)?;
        let frm_asst_u = CudaBuffer::alloc(rt, 4)?;
        let frm_audio_u = CudaBuffer::alloc(rt, meta.n_vq * 4)?;
        let frm_cont = CudaBuffer::alloc(rt, 4)?;
        let frm_tokens = CudaBuffer::alloc(rt, meta.n_vq * 4)?;

        let cuda_mem = MemoryInfo::new(
            AllocationDevice::CUDA,
            0,
            AllocatorType::Device,
            MemoryType::Default,
        )
        .map_err(|err| format!("CUDA MemoryInfo：{err}"))?;

        let mut prefill_io = prefill
            .create_binding()
            .map_err(|err| format!("prefill IoBinding：{err}"))?;
        let mut decode_io = decode
            .create_binding()
            .map_err(|err| format!("decode IoBinding：{err}"))?;
        let mut frame_io = frame
            .create_binding()
            .map_err(|err| format!("frame IoBinding：{err}"))?;

        // SAFETY: 所有 CudaBuffer 随同 *_io 一起移入 CudaCore，且声明在 *_io 与 Session 之后释放。
        unsafe {
            // prefill 绑定：present KV 直接别名到 past 前缀，零拷贝。
            bind_in(
                &mut prefill_io,
                "input_ids",
                &cuda_mem,
                pre_input_ids.ptr(),
                pre_input_ids.bytes,
                &[1, spec.prefill_seq as i64, meta.row_width as i64],
                TensorElementType::Int32,
            )?;
            bind_in(
                &mut prefill_io,
                "attention_mask",
                &cuda_mem,
                pre_mask.ptr(),
                pre_mask.bytes,
                &[1, spec.prefill_seq as i64],
                TensorElementType::Int32,
            )?;
            bind_out(
                &mut prefill_io,
                "global_hidden",
                &cuda_mem,
                pre_hidden.ptr(),
                pre_hidden.bytes,
                &[1, spec.prefill_seq as i64, meta.hidden_size as i64],
                TensorElementType::Float32,
            )?;

            // decode 绑定：past_key/value 绑定 past，present 绑定 present。
            bind_in(
                &mut decode_io,
                "input_ids",
                &cuda_mem,
                dec_input_ids.ptr(),
                dec_input_ids.bytes,
                &[1, 1, meta.row_width as i64],
                TensorElementType::Int32,
            )?;
            bind_in(
                &mut decode_io,
                "past_valid_lengths",
                &cuda_mem,
                dec_valid.ptr(),
                dec_valid.bytes,
                &[1],
                TensorElementType::Int32,
            )?;
            bind_out(
                &mut decode_io,
                "global_hidden",
                &cuda_mem,
                dec_hidden.ptr(),
                dec_hidden.bytes,
                &[1, 1, meta.hidden_size as i64],
                TensorElementType::Float32,
            )?;

            for lane in 0..lanes {
                let kind = if lane % 2 == 0 { "key" } else { "value" };
                let layer = lane / 2;
                let pre_bytes = spec.prefill_seq * stride;
                let past_bytes = spec.capacity * stride;
                let pres_bytes = (spec.capacity + 1) * stride;
                let past_ptr = past.ptr_at(lane * past_bytes, past_bytes)?;
                let pres_ptr = present.ptr_at(lane * pres_bytes, pres_bytes)?;

                bind_out(
                    &mut prefill_io,
                    &format!("present_{kind}_{layer}"),
                    &cuda_mem,
                    past_ptr,
                    pre_bytes,
                    &[
                        1,
                        spec.prefill_seq as i64,
                        spec.heads as i64,
                        spec.head_dim as i64,
                    ],
                    elem_type,
                )?;
                bind_in(
                    &mut decode_io,
                    &format!("past_{kind}_{layer}"),
                    &cuda_mem,
                    past_ptr,
                    past_bytes,
                    &[
                        1,
                        spec.capacity as i64,
                        spec.heads as i64,
                        spec.head_dim as i64,
                    ],
                    elem_type,
                )?;
                bind_out(
                    &mut decode_io,
                    &format!("present_{kind}_{layer}"),
                    &cuda_mem,
                    pres_ptr,
                    pres_bytes,
                    &[
                        1,
                        (spec.capacity + 1) as i64,
                        spec.heads as i64,
                        spec.head_dim as i64,
                    ],
                    elem_type,
                )?;
            }

            // local_fixed_sampled_frame 绑定。
            bind_in(
                &mut frame_io,
                "global_hidden",
                &cuda_mem,
                frm_hidden.ptr(),
                frm_hidden.bytes,
                &[1, meta.hidden_size as i64],
                TensorElementType::Float32,
            )?;
            bind_in(
                &mut frame_io,
                "repetition_seen_mask",
                &cuda_mem,
                frm_rep_mask.ptr(),
                frm_rep_mask.bytes,
                &[1, meta.n_vq as i64, meta.audio_codebook_size as i64],
                TensorElementType::Int32,
            )?;
            bind_in(
                &mut frame_io,
                "assistant_random_u",
                &cuda_mem,
                frm_asst_u.ptr(),
                frm_asst_u.bytes,
                &[1],
                TensorElementType::Float32,
            )?;
            bind_in(
                &mut frame_io,
                "audio_random_u",
                &cuda_mem,
                frm_audio_u.ptr(),
                frm_audio_u.bytes,
                &[1, meta.n_vq as i64],
                TensorElementType::Float32,
            )?;
            bind_out(
                &mut frame_io,
                "should_continue",
                &cuda_mem,
                frm_cont.ptr(),
                frm_cont.bytes,
                &[1, 1],
                TensorElementType::Int32,
            )?;
            bind_out(
                &mut frame_io,
                "frame_token_ids",
                &cuda_mem,
                frm_tokens.ptr(),
                frm_tokens.bytes,
                &[1, meta.n_vq as i64],
                TensorElementType::Int32,
            )?;
        }

        // 先组装为完整 CudaCore 再执行 warmup，确保预热出错时也严格按安全顺序同步并析构。
        let core = Self {
            prefill_io,
            decode_io,
            frame_io,
            prefill,
            decode,
            frame,
            past,
            present,
            pre_input_ids,
            pre_mask,
            pre_hidden,
            dec_input_ids,
            dec_valid,
            dec_hidden,
            frm_hidden,
            frm_rep_mask,
            frm_asst_u,
            frm_audio_u,
            frm_cont,
            frm_tokens,
            _stream: stream,
            rt,
            lanes,
            capacity: spec.capacity,
            prefill_seq: spec.prefill_seq,
            stride,
            hidden_bytes: meta.hidden_size * 4,
            row_width: meta.row_width,
            n_vq: meta.n_vq,
            codebook_size: meta.audio_codebook_size,
            audio_assistant_slot: meta.audio_assistant_slot,
            host_rep_mask: vec![0i32; meta.n_vq * meta.audio_codebook_size],
            host_dec_row: vec![meta.audio_assistant_slot; meta.row_width],
            host_audio_u: vec![0.0f32; meta.n_vq],
            host_tokens: vec![0i32; meta.n_vq],
        };

        if capture {
            run_binding_raw(&core.decode, &core.decode_io, "decode warmup")?;
            run_binding_raw(&core.frame, &core.frame_io, "frame warmup")?;
            core.rt.device_sync()?;
        }

        eprintln!(
            "mozart-tts: moss CUDA 就绪 kv={:?} prefill={} past={} graph={}",
            spec.dtype, spec.prefill_seq, spec.capacity, capture
        );

        Ok(core)
    }

    pub(crate) fn prefill_seq(&self) -> usize {
        self.prefill_seq
    }

    /// 逐帧生成单个 prefill 块（调用方已保证 `1 <= rows.len() <= prefill_seq < capacity`）；
    /// 每产生 1 帧音频码即回调 `on_frame`，返回 `Ok(false)` 表示被下游或 abort 中止。
    pub(crate) fn generate_chunk(
        &mut self,
        rows: &[Vec<i32>],
        abort: &Abort<'_>,
        next_u: &mut dyn FnMut() -> f32,
        on_frame: &mut dyn FnMut(&[i32]) -> Result<bool, String>,
    ) -> Result<bool, String> {
        let valid = rows.len();
        debug_assert!((1..=self.prefill_seq).contains(&valid) && valid < self.capacity);
        let max_frames = MAX_FRAMES.min(self.capacity - valid);

        // 与 moss_cuda_pipeline.py 对齐：未使用尾行置 0，由 attention_mask=0 屏蔽。
        let mut flat = vec![0i32; self.prefill_seq * self.row_width];
        for (r, row) in rows.iter().enumerate() {
            flat[r * self.row_width..(r + 1) * self.row_width].copy_from_slice(row);
        }
        let mut mask = vec![0i32; self.prefill_seq];
        mask[..valid].fill(1);
        self.pre_input_ids.upload(&flat)?;
        self.pre_mask.upload(&mask)?;
        run_binding_raw(&self.prefill, &self.prefill_io, "prefill")?;

        let mut src_hidden = self
            .pre_hidden
            .ptr_at((valid - 1) * self.hidden_bytes, self.hidden_bytes)?;
        self.host_rep_mask.fill(0);
        let debug = std::env::var_os("MOSS_DEBUG").is_some();

        for step in 0..max_frames {
            if abort.aborted() {
                self.rt.device_sync()?;
                return Ok(false);
            }
            // SAFETY: frm_hidden 与 src_hidden 均覆盖至少 hidden_bytes 有效 CUDA 显存。
            unsafe {
                self.rt
                    .copy_d2d(self.frm_hidden.ptr(), src_hidden, self.hidden_bytes)?;
            }
            self.frm_rep_mask.upload(&self.host_rep_mask)?;
            let asst_u = [next_u()];
            for u in &mut self.host_audio_u {
                *u = next_u();
            }
            self.frm_asst_u.upload(&asst_u)?;
            self.frm_audio_u.upload(&self.host_audio_u)?;
            run_binding_raw(&self.frame, &self.frame_io, "frame")?;

            let mut cont = [0i32; 1];
            self.frm_cont.download(&mut cont)?;
            if cont[0] == 0 {
                break;
            }
            self.frm_tokens.download(&mut self.host_tokens)?;
            if debug {
                eprintln!(
                    "moss cuda frame {step}: tokens={:?}",
                    &self.host_tokens[..self.host_tokens.len().min(4)]
                );
            }
            if !on_frame(&self.host_tokens)? {
                self.rt.device_sync()?;
                return Ok(false);
            }

            for (ch, &tok) in self.host_tokens.iter().enumerate() {
                if tok >= 0 && (tok as usize) < self.codebook_size {
                    self.host_rep_mask[ch * self.codebook_size + tok as usize] = 1;
                }
            }
            if step + 1 == max_frames {
                break;
            }

            self.host_dec_row[0] = self.audio_assistant_slot;
            self.host_dec_row[1..1 + self.n_vq].copy_from_slice(&self.host_tokens);
            self.dec_input_ids.upload(&self.host_dec_row)?;
            let valid_len = [(valid + step) as i32];
            self.dec_valid.upload(&valid_len)?;
            run_binding_raw(&self.decode, &self.decode_io, "decode")?;

            // 单次跨距 D2D 拷贝：把 present 物理末槽（行 capacity）搬入 past 逻辑槽（valid + step）。
            let write_slot = valid + step;
            let dpitch = self.capacity * self.stride;
            let spitch = (self.capacity + 1) * self.stride;
            let dst = self
                .past
                .ptr_at_2d(write_slot * self.stride, dpitch, self.stride, self.lanes)?;
            let src = self
                .present
                .ptr_at_2d(self.capacity * self.stride, spitch, self.stride, self.lanes)?;
            // SAFETY: ptr_at_2d 已校验全部 lanes 行的跨距区间在各自设备缓冲内。
            unsafe {
                self.rt
                    .copy_2d_d2d(dst, dpitch, src, spitch, self.stride, self.lanes)?;
            }
            src_hidden = self.dec_hidden.ptr();
        }
        self.rt.device_sync()?;
        Ok(true)
    }
}

/// SAFETY: 同 `wrap_cuda_tensor`，`ptr` 必须在 `io` 存活期间保持有效。
unsafe fn bind_in(
    io: &mut IoBinding,
    name: &str,
    mem: &MemoryInfo,
    ptr: *mut c_void,
    bytes: usize,
    shape: &[i64],
    elem: TensorElementType,
) -> Result<(), String> {
    let val = unsafe { wrap_cuda_tensor(mem, ptr, bytes, shape, elem)? };
    io.bind_input(name, &val)
        .map_err(|err| format!("bind_input {name}：{err}"))
}

/// SAFETY: 同 `wrap_cuda_tensor`，`ptr` 必须在 `io` 存活期间保持有效。
unsafe fn bind_out(
    io: &mut IoBinding,
    name: &str,
    mem: &MemoryInfo,
    ptr: *mut c_void,
    bytes: usize,
    shape: &[i64],
    elem: TensorElementType,
) -> Result<(), String> {
    let val = unsafe { wrap_cuda_tensor(mem, ptr, bytes, shape, elem)? };
    io.bind_output(name, val)
        .map_err(|err| format!("bind_output {name}：{err}"))
}
