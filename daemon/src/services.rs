//! 子服务控制：连接 pre/rvc/asr/tts/bridge、下发路由与静音、转发字幕开关、轮询状态并对账。
//! 对账以 daemon 的期望状态为准，切路由与轮询共用同一把 transition 锁。
//! llama-server 无控制协议，不建 ServiceLink，只由 supervisor 监管进程。

use crate::device::{self, AutoDevicePolicy, SwitchMode, UsbAudioDevice};
use crate::preset::PresetManager;
use crate::runtime::SharedConfig;
use crate::state::{
    lock_state, RvcParamsUnconfirmed, State, RVC_CALIBRATE_MUTE_RESTORE_REASON,
    RVC_CALIBRATE_STREAM_RESTORE_REASON, RVC_CALIBRATE_TTS_RESTORE_REASON, RVC_SESSION_REASON,
};
use crate::state_file::{BridgeRestore, SpeechStop, StateFile};
use crate::supervisor::RestartHandle;
use mozart_core::config::{Config, RvcConfig};
use mozart_core::ctl::schema::{
    Activity, AsrStatus, BridgeStatus, DeviceKind, DeviceUseRequest, EnhanceStatus, ModelEntry,
    ModelReloadData, OutputMode, OutputPhase, PreStatus, ProcessState, Response, Route,
    RvcCalibrateData, RvcRegistryEntry, RvcReloadRegistryRequest, RvcStatus, TtsStatus,
};
use mozart_core::ctl::{self, Seqpacket};
use serde_json::{json, Value};
use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

/// 5 s 闭环试音校准内部单次 RPC 有界超时（留 >= 5 s 给清理恢复，总预算 >= 20 s）。
pub(crate) const RVC_CALIBRATE_TIMEOUT: Duration = Duration::from_millis(15_000);
/// 静音后等待 pre 10 ms 淡出与采播帧稳定的窗口。
const RVC_CALIBRATE_SETTLE: Duration = Duration::from_millis(40);

pub struct Services {
    enhance: Mutex<Option<ServiceLink>>,
    config: SharedConfig,
    pre: Mutex<ServiceLink>,
    rvc: Mutex<ServiceLink>,
    asr: Mutex<ServiceLink>,
    tts: Mutex<ServiceLink>,
    bridge: Mutex<ServiceLink>,
    tts_restart: Mutex<Option<RestartHandle>>,
    device_policy: Mutex<AutoDevicePolicy>,
    transition: Mutex<()>,
}

impl Services {
    pub fn new(config: &SharedConfig) -> Self {
        let initial = config.snapshot();
        Self {
            enhance: Mutex::new(initial.enhance.as_ref().map(|_| {
                ServiceLink::new(
                    ctl::ENHANCE_HELLO,
                    initial.enhance_socket(),
                    config.clone(),
                )
            })),
            config: config.clone(),
            pre: Mutex::new(ServiceLink::new(
                ctl::PRE_HELLO,
                initial.pre_socket(),
                config.clone(),
            )),
            rvc: Mutex::new(ServiceLink::new(
                ctl::RVC_HELLO,
                initial.rvc_socket(),
                config.clone(),
            )),
            asr: Mutex::new(ServiceLink::new(
                ctl::ASR_HELLO,
                initial.asr_socket(),
                config.clone(),
            )),
            tts: Mutex::new(ServiceLink::new(
                ctl::TTS_HELLO,
                initial.tts_socket(),
                config.clone(),
            )),
            bridge: Mutex::new(ServiceLink::new(
                ctl::BRIDGE_HELLO,
                initial.bridge_socket(),
                config.clone(),
            )),
            tts_restart: Mutex::new(None),
            device_policy: Mutex::new(AutoDevicePolicy::new(
                initial.pre.capture_device.clone(),
                initial.pre.playback_device.clone(),
            )),
            transition: Mutex::new(()),
        }
    }

    pub(crate) fn set_tts_restart(&self, handle: RestartHandle) {
        *self
            .tts_restart
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
    }

    fn device_policy(&self) -> MutexGuard<'_, AutoDevicePolicy> {
        self.device_policy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn reset_device_policy(&self, config: &Config, ignore_startup_id: Option<String>) {
        self.device_policy().reset_from_config(
            config.pre.capture_device.clone(),
            config.pre.playback_device.clone(),
            ignore_startup_id,
        );
    }

    pub(crate) fn reset_device_observation(&self) {
        self.device_policy().reset_observation();
    }

    pub(crate) fn record_manual_device_switch(&self, kind: DeviceKind, device: String) {
        self.device_policy().on_manual_switch(kind, device);
    }

    pub fn refresh_enhance(&self, config: &Config) {
        *self
            .enhance
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config.enhance.as_ref().map(|_| {
            ServiceLink::new(
                ctl::ENHANCE_HELLO,
                config.enhance_socket(),
                self.config.clone(),
            )
        });
    }

    fn pre(&self) -> MutexGuard<'_, ServiceLink> {
        self.pre
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn rvc(&self) -> MutexGuard<'_, ServiceLink> {
        self.rvc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn asr(&self) -> MutexGuard<'_, ServiceLink> {
        self.asr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn tts(&self) -> MutexGuard<'_, ServiceLink> {
        self.tts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn bridge(&self) -> MutexGuard<'_, ServiceLink> {
        self.bridge
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn transition(&self) -> MutexGuard<'_, ()> {
        self.transition
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 调用方持 transition 锁；只在 pre 确认成功后提交共享配置。
    pub(crate) fn set_dsp(
        &self,
        dsp: &mozart_core::config::PreDspConfig,
    ) -> Result<(), (String, String)> {
        let req = ctl::schema::DspSetRequest {
            denoise: dsp.denoise,
            gate: dsp.gate,
            agc: dsp.agc,
            limiter: dsp.limiter,
        };
        let body = serde_json::to_vec(&req)
            .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))?;
        let data = self
            .pre()
            .call_ok(ctl::PRE_SET_DSP, &body)
            .map_err(CallError::into_rejection)?;
        validate_dsp_echo(data.data, dsp)
    }

    /// 调用方持 transition 锁；运行时设置降噪开关与/或后端，只在 pre 确认成功后返回。
    pub(crate) fn set_denoise(
        &self,
        enabled: Option<bool>,
        backend: Option<mozart_core::denoise::DenoiseBackend>,
    ) -> Result<(bool, mozart_core::denoise::DenoiseBackend), (String, String)> {
        let req = ctl::schema::DenoiseSetRequest { enabled, backend };
        let body = serde_json::to_vec(&req)
            .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))?;
        let data = self
            .pre()
            .call_ok(ctl::PRE_SET_DENOISE, &body)
            .map_err(CallError::into_rejection)?;
        validate_denoise_echo(data.data, enabled, backend)
    }

    /// 调用方持 transition 锁；只在 pre 确认成功后提交共享配置。
    pub(crate) fn set_aec(
        &self,
        aec: &mozart_core::config::PreAecConfig,
    ) -> Result<(), (String, String)> {
        let req = ctl::schema::AecSetRequest {
            enabled: aec.enabled,
        };
        let body = serde_json::to_vec(&req)
            .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))?;
        let data = self
            .pre()
            .call_ok(ctl::PRE_SET_AEC, &body)
            .map_err(CallError::into_rejection)?;
        validate_aec_echo(data.data, aec)
    }

    /// 调用方持 transition 锁；只在 pre 确认成功后提交共享配置。
    pub(crate) fn set_capture_gain(&self, capture_gain_db: f32) -> Result<(), (String, String)> {
        let req = ctl::schema::CaptureGainSetRequest { capture_gain_db };
        let body = serde_json::to_vec(&req)
            .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))?;
        let data = self
            .pre()
            .call_ok(ctl::PRE_SET_CAPTURE_GAIN, &body)
            .map_err(CallError::into_rejection)?;
        let echoed: ctl::schema::CaptureGainSetRequest =
            serde_json::from_value(data.data).map_err(|err| {
                (
                    ctl::CODE_INTERNAL.to_string(),
                    format!("pre SetCaptureGain invalid echo: {err}"),
                )
            })?;
        if (echoed.capture_gain_db - capture_gain_db).abs() > 1e-4 {
            return Err((
                ctl::CODE_INTERNAL.to_string(),
                "pre SetCaptureGain echo differs from request".to_string(),
            ));
        }
        Ok(())
    }

    /// 调用方持 transition 锁；调节当前采集声卡 ALSA 硬件混音器。
    pub(crate) fn set_mic_mixer(
        &self,
        request: &ctl::schema::MicMixerSetRequest,
    ) -> Result<Value, (String, String)> {
        let body = serde_json::to_vec(request)
            .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))?;
        let data = self
            .pre()
            .call_ok(ctl::PRE_SET_MIC_MIXER, &body)
            .map_err(CallError::into_rejection)?;
        Ok(data.data)
    }

    /// 调用方持 transition 锁；只在 pre 确认热切换成功后由调用方更新内存生效设备。
    pub(crate) fn set_device(
        &self,
        request: &mozart_core::ctl::schema::DeviceUseRequest,
    ) -> Result<Value, (String, String)> {
        let body = serde_json::to_vec(request)
            .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))?;
        let data = self
            .pre()
            .call_ok(ctl::PRE_SET_DEVICE, &body)
            .map_err(CallError::into_rejection)?;
        Ok(data.data)
    }

    // ---- rvc 控制入口：实时路由与文件数据面共用一条链路 ----
    // 文件 worker 在独立线程调用这些入口，不持 transition 锁：GPU 归 File
    // 期间 route_set 只动意图、reconcile 不碰 rvc（见下），两者天然互斥。
    // 单次 RPC 仍由 rvc 链路锁与每秒轮询串行。

    /// LoadModel：返回 StartStream 必填的 model_handle。
    pub fn load_model(&self, model_id: &str) -> Result<u64, (String, String)> {
        self.load_model_handle(model_id)
            .map_err(CallError::into_rejection)
    }

    /// TTS_LOAD_MODEL：使用 >= 30 s 扩展超时加载 MOSS-TTS-Nano / 合成引擎。
    pub(crate) fn tts_load_model(&self) -> Result<(), (String, String)> {
        let timeout = Duration::from_millis(ctl::request_timeout_ms(
            self.config.snapshot().daemon.rpc_timeout_ms,
            ctl::TTS_LOAD_MODEL,
        ));
        self.tts()
            .call_ok_with_timeout(ctl::TTS_LOAD_MODEL, b"{}", timeout)
            .map(|_| ())
            .map_err(CallError::into_rejection)
    }

    /// StartStream kind=file（D1）：total_frames 作整段结束信号。
    /// 数据面复用 [rvc] 默认 input_socket/output_socket（SPEC-03 状态门控
    /// 交接）：调用前必须先经 pre_set_file_mode(true) 让 pre 停发并释放
    /// 输出 socket，daemon 再绑定同一输出 socket。
    /// 与实时不同，Busy 不吞：已有活动流说明仲裁失守，必须失败带原因。
    /// total_samples 为解码真实采样数（尾帧补零前），rvc 攒帧后据此裁掉零尾。
    pub fn file_start_stream(
        &self,
        config: &Config,
        model_handle: u64,
        total_frames: u32,
        total_samples: u64,
    ) -> Result<(), (String, String)> {
        let mut body = stream_body(&config.rvc, model_handle);
        body["kind"] = json!("file");
        body["total_frames"] = json!(total_frames);
        body["total_samples"] = json!(total_samples);
        let text = body.to_string();
        self.rvc()
            .call_ok(ctl::RVC_START_STREAM, text.as_bytes())
            .map(|_| ())
            .map_err(CallError::into_rejection)
    }

    pub(crate) fn assert_playout(&self, request: mozart_core::ctl::schema::PlayoutSetRequest) -> Result<(), (String, String)> {
        let body = json!(request);
        let reply = self.pre().call_ok(ctl::PRE_SET_PLAYOUT, body.to_string().as_bytes())
            .map_err(CallError::into_rejection)?;
        if reply.data == body {
            Ok(())
        } else {
            Err((ctl::CODE_INTERNAL.into(), "pre did not confirm playout policy".into()))
        }
    }

    pub(crate) fn tts_ready(&self) -> Result<(), (String, String)> {
        let reply = self.tts().call_ok(ctl::TTS_GET_STATUS, b"{}")
            .map_err(CallError::into_rejection)?;
        let status: TtsStatus = serde_json::from_value(reply.data)
            .map_err(|err| (ctl::CODE_INTERNAL.into(), format!("tts status: {err}")))?;
        if status.model_loaded {
            Ok(())
        } else {
            Err((ctl::CODE_NOT_READY.into(), "TTS model not loaded".into()))
        }
    }

    /// 文件接管开关（PRE_SET_FILE_MODE）：active=true 让 pre 暂停 rvc AI
    /// 发送并释放输出 socket（pre 确认交接完成才应答）；active=false 恢复。
    /// 返回时 pre 已确认释放或恢复绑定。
    pub fn pre_set_file_mode(&self, active: bool) -> Result<(), (String, String)> {
        let body = json!({"active": active}).to_string();
        self.pre()
            .call_ok(ctl::PRE_SET_FILE_MODE, body.as_bytes())
            .map_err(CallError::into_rejection)
            .and_then(|reply| {
                if reply.data["active"].as_bool() == Some(active) {
                    Ok(())
                } else {
                    Err((ctl::CODE_INTERNAL.into(), "pre file mode acknowledgement mismatch".into()))
                }
            })
    }

    /// SetParams：实时流活动期间在下一推理块边界无中断更新会话参数与 skip_silence。
    fn set_rvc_params(&self, rvc: &RvcConfig) -> Result<(), CallError> {
        let body = set_params_body(rvc).to_string();
        self.rvc().call_ok(ctl::RVC_SET_PARAMS, body.as_bytes()).map(|_| ())
    }

    /// StopStream：实时切回 direct 与文件收尾/取消共用同一命令。
    /// 文件模式停在下一个推理检查点，可能超过 rpc_timeout_ms；超时按降级
    /// 处理（C++ 侧仍会停流），调用方不得因此卡住。
    pub fn stop_stream(&self) -> Result<(), (String, String)> {
        self.stop_stream_inner().map_err(CallError::into_rejection)
    }

    /// pre 状态快照：校准前确认 `mode_asserted && !file_mode` 用。
    pub fn pre_status(&self) -> Result<PreStatus, (String, String)> {
        let response = self
            .pre()
            .call_ok(ctl::PRE_GET_STATUS, b"{}")
            .map_err(CallError::into_rejection)?;
        serde_json::from_value::<PreStatus>(response.data)
            .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))
    }

    /// rvc 状态快照：文件 infer 段读 blocks、提交缺省模型解析与实时切换共用。
    pub fn rvc_status(&self) -> Result<RvcStatus, (String, String)> {
        let response = self
            .rvc()
            .call_ok(ctl::RVC_GET_STATUS, b"{}")
            .map_err(CallError::into_rejection)?;
        serde_json::from_value::<RvcStatus>(response.data)
            .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))
    }

    /// 调用 rvc 执行 5 s 闭环试音校准（`RVC_CALIBRATE` `0x030A`），使用有界接收超时。
    pub fn rvc_calibrate(&self, timeout: Duration) -> Result<RvcCalibrateData, (String, String)> {
        let response = match self
            .rvc()
            .call_ok_with_timeout(ctl::RVC_CALIBRATE, b"{}", timeout)
        {
            Ok(response) => response,
            Err(CallError::Transport(err)) if err.kind() == io::ErrorKind::TimedOut => {
                return Err((
                    ctl::CODE_INTERNAL.to_string(),
                    format!("rvc calibrate timed out after {}ms: {err}", timeout.as_millis()),
                ));
            }
            Err(err) => return Err(err.into_rejection()),
        };
        serde_json::from_value::<RvcCalibrateData>(response.data)
            .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))
    }

    fn load_model_handle(&self, model_id: &str) -> Result<u64, CallError> {
        let body = json!({"model_id": model_id}).to_string();
        let timeout = Duration::from_millis(ctl::request_timeout_ms(
            self.config.snapshot().daemon.rpc_timeout_ms,
            ctl::RVC_LOAD_MODEL,
        ));
        let response = self
            .rvc()
            .call_ok_with_timeout(ctl::RVC_LOAD_MODEL, body.as_bytes(), timeout)?;
        response
            .data
            .get("model_handle")
            .and_then(|value| value.as_u64())
            .ok_or_else(|| {
                CallError::Protocol("LoadModel response missing model_handle".to_string())
            })
    }

    fn stop_stream_inner(&self) -> Result<(), CallError> {
        self.rvc().call_ok(ctl::RVC_STOP_STREAM, b"{}").map(|_| ())
    }
}

/// SetParams 载荷（SPEC-03）：五项会话参数加手动调参与实时静音跳过开关。
fn set_params_body(rvc: &RvcConfig) -> Value {
    json!({
        "pitch_shift": rvc.pitch_shift,
        "index_rate": rvc.index_rate,
        "rms_mix_rate": rvc.rms_mix_rate,
        "protect": rvc.protect,
        "f0_method": rvc.f0_method,
        "manual_params": rvc.manual_params,
        "skip_silence": rvc.realtime.skip_silence,
    })
}

/// StartStream 会话参数（SPEC-03 参数边界表）：实时与文件共用 `[rvc]` 一份。
/// kind 与文件批处理字段由调用方补齐；实时流另带 `[rvc.realtime]` 旋钮。
fn stream_body(rvc: &RvcConfig, model_handle: u64) -> Value {
    let mut body = set_params_body(rvc);
    body["model_handle"] = json!(model_handle);
    body["crossfade_ms"] = json!(rvc.realtime.crossfade_ms);
    body["sola_search_ms"] = json!(rvc.realtime.sola_search_ms);
    body["startup_delay_ms"] = json!(rvc.realtime.startup_delay_ms);
    body
}

enum CallError {
    Transport(io::Error),
    Remote(Response),
    Protocol(String),
}

impl CallError {
    fn into_rejection(self) -> (String, String) {
        match self {
            CallError::Transport(err) => (ctl::CODE_NOT_READY.to_string(), err.to_string()),
            CallError::Remote(response) => (response.code, response.reason),
            CallError::Protocol(message) => (ctl::CODE_INTERNAL.to_string(), message),
        }
    }

    fn describe(&self) -> String {
        match self {
            CallError::Transport(err) => err.to_string(),
            CallError::Remote(response) => format!("{}: {}", response.code, response.reason),
            CallError::Protocol(message) => message.clone(),
        }
    }
}

struct ServiceLink {
    hello: u16,
    socket: PathBuf,
    /// RPC 超时是运行时键：每次调用读最新生效值（SPEC-04）。
    config: SharedConfig,
    conn: Option<Seqpacket>,
    next_request: u32,
}

impl ServiceLink {
    fn new(hello: u16, socket: PathBuf, config: SharedConfig) -> Self {
        Self {
            hello,
            socket,
            config,
            conn: None,
            next_request: 0,
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.config.snapshot().daemon.rpc_timeout_ms)
    }

    fn reset(&mut self) {
        self.conn = None;
    }

    fn call_ok(&mut self, type_: u16, body: &[u8]) -> Result<Response, CallError> {
        let timeout = self.timeout();
        self.call_ok_with_timeout(type_, body, timeout)
    }

    fn call_ok_with_timeout(
        &mut self,
        type_: u16,
        body: &[u8],
        timeout: Duration,
    ) -> Result<Response, CallError> {
        let response = self.call_with_timeout(type_, body, timeout)?;
        if response.status != "ok" {
            return Err(CallError::Remote(response));
        }
        Ok(response)
    }

    fn call_with_timeout(
        &mut self,
        type_: u16,
        body: &[u8],
        timeout: Duration,
    ) -> Result<Response, CallError> {
        if self.conn.is_none() {
            if let Err(err) = self.connect_and_hello() {
                self.conn = None;
                return Err(CallError::Transport(err));
            }
        }
        match self.roundtrip_with_timeout(type_, body, timeout) {
            Ok(response) => Ok(response),
            Err(err) => {
                self.conn = None;
                Err(CallError::Transport(err))
            }
        }
    }

    fn connect_and_hello(&mut self) -> io::Result<()> {
        let conn = Seqpacket::connect_timeout(&self.socket, Some(self.timeout()))?;
        self.conn = Some(conn);
        let response = match self.roundtrip(self.hello, b"{}") {
            Ok(response) => response,
            Err(err) => {
                self.conn = None;
                return Err(err);
            }
        };
        if response.status != "ok" {
            self.conn = None;
            return Err(io::Error::other(format!(
                "hello rejected: {} ({})",
                response.reason, response.code
            )));
        }
        Ok(())
    }

    fn roundtrip(&mut self, type_: u16, body: &[u8]) -> io::Result<Response> {
        let timeout = self.timeout();
        self.roundtrip_with_timeout(type_, body, timeout)
    }

    fn roundtrip_with_timeout(
        &mut self,
        type_: u16,
        body: &[u8],
        recv_timeout: Duration,
    ) -> io::Result<Response> {
        let conn = self
            .conn
            .as_ref()
            .expect("control link must be connected before roundtrip");
        self.next_request = self.next_request.wrapping_add(1);
        let request_id = self.next_request;
        conn.send_timeout(type_, request_id, body, Some(self.timeout()))?;
        let msg = conn.recv(Some(recv_timeout))?;
        let reply_type = msg.header.type_;
        let reply_id = msg.header.request_id;
        if reply_type != type_ {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response type mismatch",
            ));
        }
        if reply_id != request_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response request_id mismatch",
            ));
        }
        serde_json::from_slice(&msg.body).map_err(io::Error::other)
    }
}

#[cfg(test)]
pub fn route_set(
    state: &Mutex<State>,
    services: &Services,
    config: &Config,
    presets: &PresetManager,
    target: Route,
) -> Result<Route, (String, String)> {
    let _transition = services.transition();
    route_set_locked(state, services, config, presets, target)
}

/// 调用方已持 transition 锁（poller 仲裁应用等待槽路由时用）。
pub(crate) fn route_set_locked(
    state: &Mutex<State>,
    services: &Services,
    config: &Config,
    presets: &PresetManager,
    target: Route,
) -> Result<Route, (String, String)> {
    // 快查也必须在 transition 锁内：锁外读取会在切换进行中给出假成功应答。
    {
        let mut current = lock_state(state);
        if current.route_desired() == target && current.route_active() == target {
            return Ok(target);
        }
        if current.gpu_owner() == Some(Activity::File)
            || (current.realtime_return_pending()
                && !(target == Route::Direct && current.route_active() == Route::Rvc))
        {
            // 租约不可用时只记录最新意图；poller 在归还确认后应用。
            current.set_route_desired(target);
            return Ok(target);
        }
    }
    match target {
        Route::Direct => switch_direct(state, services),
        Route::Rvc => switch_rvc(state, services, config, presets),
    }
}

pub fn mute_set(
    state: &Mutex<State>,
    services: &Services,
    mute: bool,
) -> Result<bool, (String, String)> {
    let _transition = services.transition();
    lock_state(state).ensure_services_active()?;
    set_pre_mute(services, mute).map_err(CallError::into_rejection)?;
    lock_state(state).commit_mute(mute);
    Ok(mute)
}

// 字幕链路开关：daemon 不持有桥的活状态（SPEC-04），只转发命令并回传桥的应答数据，
// 生效值由下一秒轮询汇总进 status。转发不碰路由/静音，无需 transition 锁。

pub fn translate_set(services: &Services, enabled: bool) -> Result<Value, (String, String)> {
    let body = json!({"enabled": enabled}).to_string();
    let response = services
        .bridge()
        .call_ok(ctl::BRIDGE_TRANSLATE_SET, body.as_bytes())
        .map_err(CallError::into_rejection)?;
    Ok(response.data)
}

pub fn speech_set(services: &Services, enabled: bool) -> Result<Value, (String, String)> {
    let body = json!({"enabled": enabled}).to_string();
    let response = services
        .bridge()
        .call_ok(ctl::BRIDGE_SPEECH_SET, body.as_bytes())
        .map_err(CallError::into_rejection)?;
    Ok(response.data)
}

pub(crate) const SPEECH_STOP_REASON: &str = "speech stop fence:";

fn begin_speech_stop(
    services: &Services,
) -> Result<(mozart_core::speech::StopFence, Value), (String, String)> {
    let response = services.bridge()
        .call_ok(ctl::BRIDGE_SPEECH_STOP, br#"{"fenced":true}"#)
        .map_err(CallError::into_rejection)?;
    let cutoff_ns = response.data["cutoff_ns"].as_u64()
        .filter(|&value| mozart_core::speech::valid_timestamp(value));
    match cutoff_ns {
        Some(cutoff_ns) if response.data["speech_enabled"] == false => {
            Ok((mozart_core::speech::StopFence { cutoff_ns }, response.data))
        }
        _ => Err((ctl::CODE_INTERNAL.into(), "bridge did not confirm speech admission closed".into())),
    }
}

fn confirm_speech_stop(
    state: &Mutex<State>, services: &Services, fence: mozart_core::speech::StopFence,
) -> Result<(), (String, String)> {
    let body = serde_json::to_vec(&fence).expect("speech fence serializes");
    let confirm = |result: Result<Response, CallError>| {
        let response = result?;
        if response.data["stopped"] == true
            && response.data["cutoff_ns"].as_u64().is_some_and(|value| value >= fence.cutoff_ns)
        {
            Ok(())
        } else {
            Err(CallError::Protocol("missing or stale speech fence acknowledgement".into()))
        }
    };
    // Close the producer before confirming the playback boundary. Try both even if one fails.
    let tts = confirm(services.tts().call_ok(ctl::TTS_JOB_STOP, &body));
    let pre = confirm(services.pre().call_ok(ctl::PRE_SPEECH_STOP, &body));
    let mut state = lock_state(state);
    state.clear_degraded_prefix(SPEECH_STOP_REASON);
    let mut failure = None;
    for (peer, result) in [("pre", pre), ("tts", tts)] {
        if let Err(err) = result {
            let (code, reason) = err.into_rejection();
            let message = format!("{SPEECH_STOP_REASON} {peer}: {reason}");
            state.push_degraded(message.clone());
            failure.get_or_insert((code, message));
        }
    }
    failure.map_or(Ok(()), Err)
}

/// 在 bridge_restore 锁内推进停止。桥明确撤权后，即使后续失败也保留关闭状态。
pub fn advance_speech_stop(
    state: &Mutex<State>,
    services: &Services,
    state_file: &Mutex<StateFile>,
    pending: &mut BridgeRestore,
) -> Result<Value, (String, String)> {
    let (fence, data) = match pending.speech_stop {
        Some(SpeechStop::Fence(fence)) => (fence, json!({"speech_enabled":false,"cutoff_ns":fence.cutoff_ns})),
        Some(SpeechStop::Withdraw) | None => match begin_speech_stop(services) {
            Ok((fence, data)) => {
                pending.speech_stop = Some(SpeechStop::Fence(fence));
                pending.clear_fence = None;
                pending.speech = None;
                let saved = state_file.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
                    .set_key("bridge.speech_enabled", json!(false));
                if let Err(err) = saved {
                    lock_state(state).push_degraded(format!("state file write bridge.speech_enabled: {err}"));
                }
                (fence, data)
            }
            Err((code, reason)) => {
                pending.speech_stop = Some(SpeechStop::Withdraw);
                let reason = format!("{SPEECH_STOP_REASON} bridge: {reason}");
                let mut state = lock_state(state);
                state.clear_degraded_prefix(SPEECH_STOP_REASON);
                state.push_degraded(reason.clone());
                return Err((code, reason));
            }
        },
    };
    confirm_speech_stop(state, services, fence)?;
    pending.speech_stop = None;
    Ok(data)
}

/// 清空待播报队列并中止在途播报，保持桥播报开关与托管模式不变。
pub fn clear_speech_queue(
    state: &Mutex<State>,
    services: &Services,
    pending: &mut BridgeRestore,
) -> Result<Value, (String, String)> {
    let response = services
        .bridge()
        .call_ok(ctl::BRIDGE_SPEECH_CLEAR, br#"{"fenced":true}"#)
        .map_err(CallError::into_rejection)?;
    let cutoff_ns = response.data["cutoff_ns"]
        .as_u64()
        .filter(|&value| mozart_core::speech::valid_timestamp(value))
        .ok_or_else(|| {
            (
                ctl::CODE_INTERNAL.into(),
                "bridge did not return valid speech clear cutoff".into(),
            )
        })?;
    let fence = mozart_core::speech::StopFence { cutoff_ns };
    pending.clear_fence = Some(fence);
    confirm_speech_stop(state, services, fence)?;
    pending.clear_fence = None;
    Ok(response.data)
}

/// 在轮询周期对尚未确认的清队列屏障进行对账，恢复后自动清除残留降级状态。
pub fn advance_speech_clear(
    state: &Mutex<State>,
    services: &Services,
    pending: &mut BridgeRestore,
) {
    let Some(fence) = pending.clear_fence else {
        return;
    };
    if confirm_speech_stop(state, services, fence).is_ok() {
        pending.clear_fence = None;
    }
}

/// 启动/重启恢复（SPEC-04）：把状态文件的字幕开关覆盖一次性下发到桥。
/// 调用方须持 `pending` 锁，避免与并发开关命令交错覆写；成功一项清一项，
/// 桥未就绪下一轮重试。活权威在桥，运行时不对账。
pub fn restore_bridge_switches(services: &Services, pending: &mut BridgeRestore) {
    if let Some(enabled) = pending.translate {
        if translate_set(services, enabled).is_ok() {
            pending.translate = None;
        }
    }
    if let Some(enabled) = pending.speech.filter(|&enabled| !enabled || pending.speech_stop.is_none()) {
        if speech_set(services, enabled).is_ok() {
            pending.speech = None;
        }
    }
}

fn is_peer_absent(err: &CallError) -> bool {
    matches!(
        err,
        CallError::Transport(io_err)
            if matches!(
                io_err.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            )
    )
}

struct TtsVramYieldGuard<'a>(&'a Mutex<State>);

impl Drop for TtsVramYieldGuard<'_> {
    fn drop(&mut self) {
        lock_state(self.0).set_tts_vram_yielding(false);
    }
}

/// 卸载已加载的 TTS 后执行计划内进程回收（`--defer-load`，不计崩溃 `restarts`），
/// 使 ORT/CUDA 统一内存与显存上下文彻底归还系统，防止切换 RVC 时触及 8 GB 内存红线。
fn recycle_tts_after_unload(
    state: &Mutex<State>,
    services: &Services,
    old_pid: Option<u32>,
) {
    let handle = services
        .tts_restart
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let Some(handle) = handle else {
        return;
    };
    lock_state(state).set_tts_vram_yielding(true);
    let _guard = TtsVramYieldGuard(state);
    services.tts().reset();
    if handle.restart(services.config.snapshot()).is_err() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        let (proc_state, pid) = lock_state(state).tts_process();
        if proc_state == ProcessState::Running && pid.is_some() && pid != old_pid {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    services.tts().reset();
    while Instant::now() < deadline {
        if services.tts().call_ok(ctl::TTS_GET_STATUS, b"{}").is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(crate) fn unload_tts_for_mode(
    state: &Mutex<State>,
    services: &Services,
) -> Result<(), (String, String)> {
    let (absent, was_loaded, old_pid) = {
        let current = lock_state(state);
        let (_, pid) = current.tts_process();
        (current.tts_absent(), current.tts_model_loaded(), pid)
    };
    if absent {
        return Ok(());
    }
    let reply = services.tts().call_ok(ctl::TTS_UNLOAD_MODEL, b"{}");
    match reply {
        Ok(_) => {
            lock_state(state).set_tts_model_loaded(false);
            if was_loaded {
                recycle_tts_after_unload(state, services, old_pid);
            }
            Ok(())
        }
        Err(err) if is_peer_absent(&err) => {
            lock_state(state).set_tts_model_loaded(false);
            Ok(())
        }
        Err(err) => Err(err.into_rejection()),
    }
}

pub(crate) fn unload_rvc_for_mode(
    state: &Mutex<State>,
    services: &Services,
) -> Result<(), (String, String)> {
    if lock_state(state).rvc_absent() {
        return Ok(());
    }
    match services.rvc().call_ok(ctl::RVC_UNLOAD_MODEL, b"{}") {
        Ok(_) => {
            lock_state(state).set_rvc_idle();
            Ok(())
        }
        Err(err) if is_peer_absent(&err) => {
            lock_state(state).set_rvc_idle();
            Ok(())
        }
        Err(err) => Err(err.into_rejection()),
    }
}

pub(crate) fn tts_load_model_for_mode(
    state: &Mutex<State>,
    services: &Services,
) -> Result<(), (String, String)> {
    services.tts_load_model()?;
    let mut state = lock_state(state);
    state.set_tts_model_loaded(true);
    state.clear_degraded_prefix(RVC_CALIBRATE_TTS_RESTORE_REASON);
    Ok(())
}

fn switch_direct(state: &Mutex<State>, services: &Services) -> Result<Route, (String, String)> {
    set_pre_route(services, Route::Direct).map_err(CallError::into_rejection)?;
    lock_state(state).commit_route(Route::Direct);
    return_realtime_lease(state, services);
    Ok(Route::Direct)
}

/// 调用方持 transition 锁。只归还实时租约，不改已应用路由。
fn return_realtime_lease(state: &Mutex<State>, services: &Services) {
    let release = stop_rvc_stream(services);
    let mut state = lock_state(state);
    if release.is_ok() {
        state.set_rvc_params_unconfirmed(None);
        state.clear_degraded_prefix(RVC_CALIBRATE_STREAM_RESTORE_REASON);
    }
    state.record_realtime_return(release.err().map(|err| err.describe()));
}

/// rvc 模型清单（RVC_LIST_MODELS）。model list 命令转发用；文件入队不预检
/// 模型存在性，缺失统一由推理层 LoadModel 运行时报错（SPEC-10）。
pub(crate) fn list_models(services: &Services) -> Result<Vec<ModelEntry>, (String, String)> {
    let response = services
        .rvc()
        .call_ok(ctl::RVC_LIST_MODELS, b"{}")
        .map_err(CallError::into_rejection)?;
    let models = response.data.get("models").cloned().ok_or_else(|| {
        (
            ctl::CODE_INTERNAL.to_string(),
            "ListModels response missing models".to_string(),
        )
    })?;
    serde_json::from_value::<Vec<ModelEntry>>(models)
        .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))
}

/// 热重载 `rvc` 模型注册表（SPEC-13，`RVC_RELOAD_REGISTRY` `0x0309`）：
/// 从最新配置收集全部 `type == "rvc"` 的 `[[models]]` 条目；若业务服务已停或
/// `rvc` 尚未运行，不强行连接 `rvc`，仅返回最新注册数（下次起服直读最新 TOML）。
/// 调用方须已持 transition 锁。
pub(crate) fn reload_rvc_registry(
    state: &Mutex<State>,
    services: &Services,
    config: &Config,
) -> Result<u32, (String, String)> {
    let mut models = Vec::new();
    for entry in &config.models {
        if entry.model_type != "rvc" {
            continue;
        }
        let path = entry.path.to_str().ok_or_else(|| {
            (
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                format!("model '{}' path is not valid UTF-8", entry.id),
            )
        })?;
        models.push(RvcRegistryEntry {
            id: entry.id.clone(),
            path: path.to_string(),
        });
    }
    let count = u32::try_from(models.len()).map_err(|_| {
        (
            ctl::CODE_INTERNAL.to_string(),
            "registered rvc model count exceeds u32".to_string(),
        )
    })?;
    let should_notify = {
        let current = lock_state(state);
        current.rvc_ready() || current.rvc_process_active()
    };
    if !should_notify {
        return Ok(count);
    }
    let request = RvcReloadRegistryRequest { models };
    let body = serde_json::to_vec(&request)
        .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))?;
    let response = services
        .rvc()
        .call_ok(ctl::RVC_RELOAD_REGISTRY, &body)
        .map_err(CallError::into_rejection)?;
    let data: ModelReloadData = serde_json::from_value(response.data).map_err(|err| {
        (
            ctl::CODE_INTERNAL.to_string(),
            format!("ReloadRegistry invalid response: {err}"),
        )
    })?;
    Ok(data.count)
}

fn switch_rvc(
    state: &Mutex<State>,
    services: &Services,
    config: &Config,
    presets: &PresetManager,
) -> Result<Route, (String, String)> {
    let status = services.rvc_status()?;
    let model_id = resolve_model_id(&config.rvc, &status)?;
    if !realtime_stream_matches(&status, &model_id) {
        // 模型切换：先读校验预设，LoadModel 成功后再写基线；同模型复用 live 参数。
        let resolution = presets.resolve_for_model_locked(&model_id)?;
        let handle = services
            .load_model_handle(&model_id)
            .map_err(CallError::into_rejection)?;
        let fresh = presets.commit_for_model_locked(&model_id, resolution)?;
        if let Err(error) = start_rvc_stream_with_handle(services, &fresh.rvc, handle, true) {
            // 明确拒绝未起流；其余错误可能是起流后丢失应答。
            if !matches!(&error, CallError::Remote(_)) {
                return_realtime_lease(state, services);
            }
            return Err(error.into_rejection());
        }
    }

    let pre_result = {
        let mut pre = services.pre();
        pre.call_ok(ctl::PRE_SET_ROUTE, br#"{"route":"rvc"}"#)
            .map_err(CallError::into_rejection)
    };
    if let Err(rejection) = pre_result {
        return_realtime_lease(state, services);
        return Err(rejection);
    }

    lock_state(state).commit_route(Route::Rvc);
    Ok(Route::Rvc)
}

fn resolve_model_id(rvc: &RvcConfig, status: &RvcStatus) -> Result<String, (String, String)> {
    if !rvc.model_id.is_empty() {
        return Ok(rvc.model_id.clone());
    }
    status.model_id.clone().ok_or_else(|| {
        (
            ctl::CODE_NOT_READY.to_string(),
            "no model loaded and rvc.model_id is empty".to_string(),
        )
    })
}

/// 实时流是否已按期望跑起来。文件流残留（StopStream 超时等）不算实时流：
/// 只比 state/model 会把 kind=file 的流误判为可用，pre 切到 rvc 后无输出。
fn realtime_stream_matches(status: &RvcStatus, model_id: &str) -> bool {
    status.state == "streaming"
        && status.stream_kind.as_deref() == Some("realtime")
        && status.model_id.as_deref() == Some(model_id)
}

/// StartStream 结果：`Started` 为本次按请求起流；`Running` 为 Busy 被
/// `busy_ok` 入口当作已有流。rvc 不回报在跑流的参数，`Running` 时无法确认。
enum StartOutcome {
    Started,
    Running,
}

fn start_rvc_stream(
    services: &Services,
    rvc: &RvcConfig,
    model_id: &str,
    busy_ok: bool,
) -> Result<StartOutcome, CallError> {
    let handle = services.load_model_handle(model_id)?;
    start_rvc_stream_with_handle(services, rvc, handle, busy_ok)
}

/// 已知 model_handle 的起流：预设载入把 LoadModel 夹在读校验与写基线之间，
/// 调用方先取 handle、提交预设后再起流。
fn start_rvc_stream_with_handle(
    services: &Services,
    rvc: &RvcConfig,
    handle: u64,
    busy_ok: bool,
) -> Result<StartOutcome, CallError> {
    let mut body = stream_body(rvc, handle);
    body["kind"] = json!("realtime");
    let text = body.to_string();
    let mut rvc = services.rvc();
    match rvc.call_ok(ctl::RVC_START_STREAM, text.as_bytes()) {
        Ok(_) => Ok(StartOutcome::Started),
        // 路由切换/对账时已有流视为就绪；config set 重启链路要求确认新参生效，
        // Busy 说明流未按新参重建，按失败处理。
        Err(err) => match &err {
            CallError::Remote(response) if busy_ok && response.code == ctl::CODE_BUSY => {
                Ok(StartOutcome::Running)
            }
            _ => Err(err),
        },
    }
}

fn stop_rvc_stream(services: &Services) -> Result<(), CallError> {
    services.stop_stream_inner()
}

fn set_pre_route(services: &Services, route: Route) -> Result<(), CallError> {
    let body = json!({"route": route}).to_string();
    services
        .pre()
        .call_ok(ctl::PRE_SET_ROUTE, body.as_bytes())
        .map(|_| ())
}

fn set_pre_mute(services: &Services, mute: bool) -> Result<(), CallError> {
    let body = json!({"mute": mute}).to_string();
    services
        .pre()
        .call_ok(ctl::PRE_SET_MUTE, body.as_bytes())
        .map(|_| ())
}

impl Services {
    pub(crate) fn try_transition(&self) -> Option<MutexGuard<'_, ()>> {
        match self.transition.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
        }
    }
}

pub fn poll(
    state: &Mutex<State>,
    services: &Services,
    config: &Config,
    presets: &PresetManager,
) {
    let mut degraded = Vec::new();
    let device_epoch = services.device_policy().epoch();
    let enhance_status = poll_enhance(services, &mut degraded);
    let mut pre_status = poll_pre(services, &mut degraded);
    let rvc_status = poll_rvc(services, &mut degraded);
    let asr_status = poll_asr(services, &mut degraded);
    let mut tts_status = poll_tts(services, &mut degraded);
    let bridge_status = poll_bridge(services, &mut degraded);

    let transition = match services.transition.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Poisoned(poisoned)) => {
            degraded.push("transition lock poisoned; recovered".to_string());
            Some(poisoned.into_inner())
        }
    };
    if let Some(_transition) = transition {
        if !lock_state(state).services_active() {
            return;
        }
        reconcile_pre_mode(
            state,
            services,
            pre_status.as_ref(),
            &mut degraded,
        );
        // 若 poll_pre 与获取 transition 之间发生过 device use / restart pre，丢弃旧快照留待下轮对账。
        if services.device_policy().epoch() == device_epoch {
            reconcile_devices(services, config, pre_status.as_mut(), &mut degraded);
        } else if let Some(pre) = pre_status.as_ref() {
            append_device_degraded(services, config, pre, &mut degraded);
        }
        reconcile(
            state,
            services,
            config,
            presets,
            pre_status.as_ref(),
            rvc_status.as_ref(),
            tts_status.as_mut(),
            &mut degraded,
        );
    } else if let Some(pre) = pre_status.as_ref() {
        append_device_degraded(services, config, pre, &mut degraded);
    }

    let mut state = lock_state(state);
    if !state.services_active() {
        return;
    }
    state.set_enhance_status(enhance_status);
    state.set_pre_status(pre_status);
    state.set_rvc_status(rvc_status);
    state.set_asr_status(asr_status);
    state.set_tts_status(tts_status);
    state.set_bridge_status(bridge_status);
    state.set_degraded(degraded);
}

fn poll_enhance(services: &Services, degraded: &mut Vec<String>) -> Option<EnhanceStatus> {
    let mut link = services
        .enhance
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let enhance = link.as_mut()?;
    match enhance.call_ok(ctl::ENHANCE_GET_STATUS, b"{}") {
        Ok(response) => match serde_json::from_value::<EnhanceStatus>(response.data) {
            Ok(status) => {
                if let Some(error) = &status.last_error {
                    degraded.push(format!("enhance: {error}"));
                }
                Some(status)
            }
            Err(err) => {
                degraded.push(format!("enhance status parse: {err}"));
                None
            }
        },
        Err(err) => {
            degraded.push(format!("enhance status: {}", err.describe()));
            None
        }
    }
}

fn pre_enhancement_degraded(status: &PreStatus, degraded: &mut Vec<String>) {
    if let Some(enhancement) = &status.enhancement {
        if enhancement.enabled {
            if !enhancement.connected {
                degraded.push("pre enhancement: disconnected".to_string());
            }
            if let Some(error) = &enhancement.last_error {
                degraded.push(format!("pre enhancement: {error}"));
            }
        }
    }
}

fn pre_aec_degraded(status: &PreStatus, degraded: &mut Vec<String>) {
    if let Some(aec) = &status.aec {
        if aec.enabled {
            if let Some(error) = &aec.last_error {
                degraded.push(format!("pre aec: {error}"));
            }
        }
    }
}

fn poll_pre(services: &Services, degraded: &mut Vec<String>) -> Option<PreStatus> {
    let mut pre = services.pre();
    match pre.call_ok(ctl::PRE_GET_STATUS, b"{}") {
        Ok(response) => match serde_json::from_value::<PreStatus>(response.data) {
            Ok(status) => {
                pre_enhancement_degraded(&status, degraded);
                pre_aec_degraded(&status, degraded);
                Some(status)
            }
            Err(err) => {
                degraded.push(format!("pre status parse: {err}"));
                None
            }
        },
        Err(err) => {
            degraded.push(format!("pre status: {}", err.describe()));
            None
        }
    }
}

fn append_device_degraded(
    services: &Services,
    config: &Config,
    pre: &PreStatus,
    degraded: &mut Vec<String>,
) {
    let reasons = services.device_policy().degraded_reasons(
        &pre.capture_device,
        pre.capture_active,
        config.pre.capture_file.is_some(),
        &pre.playback_device,
        pre.playback_active,
    );
    degraded.extend(reasons);
}

/// 真实 USB 音频设备热插拔与待机降级对账：调用方已持 transition 锁；
/// 枚举与 `PRE_SET_DEVICE` RPC 在 `device_policy`/`state` 锁外执行，避免阻塞状态快照读取。
fn reconcile_devices(
    services: &Services,
    config: &Config,
    pre_status: Option<&mut PreStatus>,
    degraded: &mut Vec<String>,
) {
    let Some(pre) = pre_status else {
        return;
    };
    let usb_devices = match device::list_usb_audio() {
        Ok(devices) => devices,
        Err((_, reason)) => {
            degraded.push(format!("usb device probe: {reason}"));
            append_device_degraded(services, config, pre, degraded);
            return;
        }
    };
    reconcile_devices_with(services, config, pre, &usb_devices, Instant::now(), degraded);
}

fn reconcile_devices_with(
    services: &Services,
    config: &Config,
    pre: &mut PreStatus,
    usb_devices: &[UsbAudioDevice],
    now: Instant,
    degraded: &mut Vec<String>,
) {
    let capture_file_active = config.pre.capture_file.is_some();
    let plans = services
        .device_policy()
        .plan_switches(pre, capture_file_active, usb_devices, now);
    for plan in plans {
        let req = DeviceUseRequest {
            kind: plan.kind,
            device: plan.target.clone(),
        };
        match services.set_device(&req) {
            Ok(_) => {
                let mut live = (*services.config.snapshot()).clone();
                match plan.kind {
                    DeviceKind::Capture => {
                        live.pre.capture_device = plan.target.clone();
                        pre.capture_device = plan.target.clone();
                        pre.capture_active = true;
                    }
                    DeviceKind::Playback => {
                        live.pre.playback_device = plan.target.clone();
                        pre.playback_device = plan.target.clone();
                        pre.playback_active = true;
                    }
                }
                services.config.replace(live);
                services.device_policy().record_result(&plan, Ok(()), now);
                let label = match plan.mode {
                    SwitchMode::RestorePreferred => "restore",
                    SwitchMode::AdoptNew => "hotplug",
                    SwitchMode::Fallback => "fallback",
                };
                eprintln!(
                    "mozart-daemon: auto-switched {} device to {} ({label})",
                    plan.kind.as_str(),
                    plan.target
                );
            }
            Err((code, reason)) => {
                let detail = format!("{code}: {reason}");
                services
                    .device_policy()
                    .record_result(&plan, Err(&detail), now);
            }
        }
    }
    append_device_degraded(services, config, pre, degraded);
}

fn poll_rvc(services: &Services, degraded: &mut Vec<String>) -> Option<RvcStatus> {
    let mut rvc = services.rvc();
    match rvc.call_ok(ctl::RVC_GET_STATUS, b"{}") {
        Ok(response) => match serde_json::from_value::<RvcStatus>(response.data) {
            Ok(status) => Some(status),
            Err(err) => {
                degraded.push(format!("rvc status parse: {err}"));
                None
            }
        },
        Err(err) => {
            degraded.push(format!("rvc status: {}", err.describe()));
            None
        }
    }
}

fn poll_asr(services: &Services, degraded: &mut Vec<String>) -> Option<AsrStatus> {
    let mut asr = services.asr();
    match asr.call_ok(ctl::ASR_GET_STATUS, b"{}") {
        Ok(response) => match serde_json::from_value::<AsrStatus>(response.data) {
            Ok(status) => Some(status),
            Err(err) => {
                degraded.push(format!("asr status parse: {err}"));
                None
            }
        },
        Err(err) => {
            degraded.push(format!("asr status: {}", err.describe()));
            None
        }
    }
}

fn poll_tts(services: &Services, degraded: &mut Vec<String>) -> Option<TtsStatus> {
    let mut tts = services.tts();
    match tts.call_ok(ctl::TTS_GET_STATUS, b"{}") {
        Ok(response) => match serde_json::from_value::<TtsStatus>(response.data) {
            Ok(status) => Some(status),
            Err(err) => {
                degraded.push(format!("tts status parse: {err}"));
                None
            }
        },
        Err(err) => {
            degraded.push(format!("tts status: {}", err.describe()));
            None
        }
    }
}

fn poll_bridge(services: &Services, degraded: &mut Vec<String>) -> Option<BridgeStatus> {
    let mut bridge = services.bridge();
    match bridge.call_ok(ctl::BRIDGE_GET_STATUS, b"{}") {
        Ok(response) => match serde_json::from_value::<BridgeStatus>(response.data) {
            Ok(status) => Some(status),
            Err(err) => {
                degraded.push(format!("bridge status parse: {err}"));
                None
            }
        },
        Err(err) => {
            degraded.push(format!("bridge status: {}", err.describe()));
            None
        }
    }
}

/// 权威对账 pre 数据面模式（SPEC-04 单一权威）：pre 的 rvc AI 支路仅在 daemon
/// 断言实时态时活跃，pre 启动/重启后不单边 reclaim，等 daemon 断言。daemon 每轮
/// 在文件租约外重新断言 pre 实时态；文件租约期间由文件协调器负责。
fn reconcile_pre_mode(
    state: &Mutex<State>,
    services: &Services,
    pre_status: Option<&PreStatus>,
    degraded: &mut Vec<String>,
) {
    let Some(pre) = pre_status else {
        return;
    };
    // 文件租约期间由协调器独占交接，包括失败后的归还。
    if lock_state(state).gpu_owner() == Some(Activity::File) {
        return;
    }
    let restarted = {
        let state = lock_state(state);
        state.pre_startup_id() != Some(pre.startup_id.as_str())
    };
    let needs_assert = restarted || !pre.mode_asserted || pre.file_mode;
    if needs_assert {
        if let Err((code, reason)) = services.pre_set_file_mode(false) {
            degraded.push(format!("pre mode assert: {code}: {reason}"));
        }
    }
    lock_state(state).set_pre_startup_id(Some(pre.startup_id.clone()));
}

fn reconcile(
    state: &Mutex<State>,
    services: &Services,
    config: &Config,
    presets: &PresetManager,
    pre_status: Option<&PreStatus>,
    rvc_status: Option<&RvcStatus>,
    mut tts_status: Option<&mut TtsStatus>,
    degraded: &mut Vec<String>,
) {
    let (
        desired,
        mut active,
        mute,
        gpu_owner,
        mut returning_realtime,
        playout,
        reattaching,
        applied_mode,
    ) = {
        let mut state = lock_state(state);
        if let Some(pre) = pre_status {
            crate::mode::observe_pre_playout(&mut state, pre);
        }
        if let Some(tts) = tts_status.as_deref() {
            if tts.model_loaded {
                if state.output_mode.as_ref().is_some_and(|mode| {
                    mode.requested == OutputMode::Broadcast && mode.phase == OutputPhase::Applied
                }) {
                    state.clear_degraded_prefix(RVC_CALIBRATE_TTS_RESTORE_REASON);
                }
            } else if let Some(mode) = state.output_mode.as_mut() {
                if mode.requested == OutputMode::Broadcast && mode.phase == OutputPhase::Applied {
                    mode.phase = OutputPhase::Routing;
                    mode.applied = None;
                }
            }
        }
        (
            state.route_desired(),
            state.route_active(),
            state.mute(),
            state.gpu_owner(),
            state.realtime_return_pending(),
            state.playout_policy,
            state.output_mode.as_ref().is_some_and(|mode| {
                mode.phase == mozart_core::ctl::schema::OutputPhase::ReattachingPlayout
            }),
            state.output_mode.as_ref().and_then(|mode| {
                (mode.phase == OutputPhase::Applied)
                    .then_some(mode.applied)
                    .flatten()
            }),
        )
    };

    if matches!(applied_mode, Some(OutputMode::Direct | OutputMode::Rvc))
        && tts_status.as_deref().is_some_and(|tts| tts.model_loaded)
    {
        match unload_tts_for_mode(state, services) {
            Ok(()) => {
                if let Some(tts) = tts_status.as_deref_mut() {
                    tts.model_loaded = false;
                }
            }
            Err((code, reason)) => {
                degraded.push(format!("tts unload reconcile: {code}: {reason}"));
            }
        }
    }

    // 文件任务持有 GPU 时 rvc 流归文件数据面，实时对账不得停/起流；
    // pre 路由/静音仍按 active（direct）对账。
    let file_gpu = gpu_owner == Some(Activity::File);

    // 若主动路由已是 Direct（如校准故障处于 ReturningRealtime 时切回直通），
    // 直接执行 switch_direct，不先重起实时流再确认实时租约。
    let mut switched_direct_here = false;
    if active == Route::Rvc && !file_gpu && desired == Route::Direct && returning_realtime {
        switched_direct_here = true;
        match switch_direct(state, services) {
            Ok(_) => {
                let current = lock_state(state);
                active = current.route_active();
                returning_realtime = current.realtime_return_pending();
            }
            Err((code, reason)) => {
                degraded.push(format!("rvc direct reconcile: {code}: {reason}"));
            }
        }
    }

    // rvc 方向与 switch_rvc 同序：先确保实时流在跑，再让 pre 切到 rvc。
    // 双偏（rvc 重启 + pre 路由偏）时先切路由，起流窗口内 pre 发往 rvc
    // 的帧会丢。流未就绪本轮不切 rvc 路由，下一轮重试。
    let rvc_route_ready = if file_gpu || active != Route::Rvc {
        true
    } else if switched_direct_here {
        false
    } else {
        ensure_realtime_stream(services, &config.rvc, rvc_status, presets, degraded)
    };

    let mut pre_mute_confirmed = false;
    if let Some(status) = pre_status {
        // Do not open a restarted pre until the intended real-time source is ready.
        // The gate RPC asserts its route and mute together, including on reconnect.
        let opens_realtime = matches!(playout,
            mozart_core::ctl::schema::PlayoutPolicy::Legacy | mozart_core::ctl::schema::PlayoutPolicy::RealtimeOnly);
        let playout_ready = !opens_realtime || rvc_route_ready;
        if reattaching || (status.playout_policy != playout && playout_ready) {
            let result = if playout_ready {
                let request = mozart_core::ctl::schema::PlayoutSetRequest { policy: playout, route: active, mute };
                services.assert_playout(request).map_err(|(code, reason)| format!("pre playout: {code}: {reason}"))
            } else {
                Err("waiting for RVC before restoring pre playout".into())
            };
            if let Err(reason) = &result {
                degraded.push(reason.clone());
            } else {
                pre_mute_confirmed = true;
            }
            if reattaching {
                crate::mode::finish_pre_reattach(&mut lock_state(state), result);
            }
        } else {
            if status.route != active && rvc_route_ready {
                if let Err(err) = set_pre_route(services, active) {
                    degraded.push(format!("pre route apply: {}", err.describe()));
                }
            }
            if status.mute == mute {
                pre_mute_confirmed = true;
            } else if let Err(err) = set_pre_mute(services, mute) {
                degraded.push(format!("pre mute apply: {}", err.describe()));
            } else {
                pre_mute_confirmed = true;
            }
        }
    }
    if pre_mute_confirmed {
        lock_state(state).clear_degraded_prefix(RVC_CALIBRATE_MUTE_RESTORE_REASON);
    }

    if active == Route::Rvc {
        if !switched_direct_here && !file_gpu && rvc_route_ready {
            let mut current = lock_state(state);
            current.clear_degraded_prefix(RVC_CALIBRATE_STREAM_RESTORE_REASON);
            current.confirm_realtime_lease();
        }
    } else if !switched_direct_here {
        if returning_realtime {
            // 用本轮串行 StopStream 应答确认；轮询快照在拿锁前采集，可能早于归还。
            return_realtime_lease(state, services);
        } else if !file_gpu
            && active == Route::Direct
            && rvc_status.is_some_and(|status| status.state == "streaming")
        {
            // 锁外快照可能早于另一转换已确认的停流；不能据此重占租约。
            match services.rvc_status() {
                Ok(fresh) if fresh.state == "streaming" => return_realtime_lease(state, services),
                Ok(_) => {}
                Err((code, reason)) => degraded.push(format!("rvc direct reconcile: {code}: {reason}")),
            }
        }
    }
}

/// 实时流是否已按期望就绪：已在跑或本轮起流成功为 true。
/// rvc 缺席、模型不可解析或起流失败为 false，原因记入 degraded。
fn ensure_realtime_stream(
    services: &Services,
    rvc: &RvcConfig,
    status: Option<&RvcStatus>,
    presets: &PresetManager,
    degraded: &mut Vec<String>,
) -> bool {
    let Some(status) = status else {
        return false;
    };
    let model_id = match resolve_model_id(rvc, status) {
        Ok(model_id) => model_id,
        Err((code, reason)) => {
            degraded.push(format!("rvc stream apply: {code}: {reason}"));
            return false;
        }
    };
    if realtime_stream_matches(status, &model_id) {
        return true;
    }
    let resolution = match presets.resolve_for_model_locked(&model_id) {
        Ok(resolution) => resolution,
        Err((code, reason)) => {
            degraded.push(format!("rvc preset load: {code}: {reason}"));
            return false;
        }
    };
    // LoadModel 成功后才写基线：加载失败时 live 参数仍属已加载模型。
    let handle = match services.load_model_handle(&model_id) {
        Ok(handle) => handle,
        Err(err) => {
            degraded.push(format!("rvc stream apply: {}", err.describe()));
            return false;
        }
    };
    let fresh = match presets.commit_for_model_locked(&model_id, resolution) {
        Ok(config) => config,
        Err((code, reason)) => {
            degraded.push(format!("rvc preset load: {code}: {reason}"));
            return false;
        }
    };
    match start_rvc_stream_with_handle(services, &fresh.rvc, handle, true) {
        Ok(_) => true,
        Err(err) => {
            degraded.push(format!("rvc stream apply: {}", err.describe()));
            false
        }
    }
}

/// config set rvc.<会话参数> 的生效配置合并（SPEC-04）：只吸收本次写入的键，
/// 其余 rvc 键保留旧生效值。未随本次写入应用的 TOML 新基线（如失败恢复后
/// 留下的 pitch）不得混入，否则 status 与在跑流不一致；这些基线等对应键
/// 再次写入或 daemon 重启时应用。未知会话键返回错误而不是 panic：core 新增
/// RVC 运行时键时控制线程保持可用。
pub(crate) fn merge_session_key(
    key: &str,
    old: &RvcConfig,
    fresh: &RvcConfig,
) -> Result<RvcConfig, (String, String)> {
    let mut merged = old.clone();
    match key {
        "rvc.pitch_shift" => merged.pitch_shift = fresh.pitch_shift,
        "rvc.index_rate" => merged.index_rate = fresh.index_rate,
        "rvc.f0_method" => merged.f0_method.clone_from(&fresh.f0_method),
        "rvc.rms_mix_rate" => merged.rms_mix_rate = fresh.rms_mix_rate,
        "rvc.protect" => merged.protect = fresh.protect,
        "rvc.manual_params" => merged.manual_params = fresh.manual_params,
        "rvc.realtime.crossfade_ms" => merged.realtime.crossfade_ms = fresh.realtime.crossfade_ms,
        "rvc.realtime.sola_search_ms" => {
            merged.realtime.sola_search_ms = fresh.realtime.sola_search_ms
        }
        "rvc.realtime.startup_delay_ms" => {
            merged.realtime.startup_delay_ms = fresh.realtime.startup_delay_ms
        }
        "rvc.realtime.skip_silence" => merged.realtime.skip_silence = fresh.realtime.skip_silence,
        other => {
            return Err((
                ctl::CODE_INTERNAL.to_string(),
                format!("{RVC_SESSION_REASON}: no orchestration for key {other}"),
            ));
        }
    }
    Ok(merged)
}

/// config set rvc.<会话参数> 与 preset use 的实时链路编排（SPEC-04）：
/// 写 TOML 由 core/preset 完成，daemon 负责应用。调用方须持 transition 锁，
/// 并在返回 Ok 后、释放锁前替换生效配置，避免轮询在替换前用旧快照起流。
/// `new` 只含本次写入键的改动（见 `merge_session_key`）：
/// - `crossfade_ms` / `sola_search_ms` / `startup_delay_ms` 决定流缓冲结构，
///   变化且实时流在跑时走 `StopStream`→`StartStream`（失败用旧参恢复）；
/// - 热更参数变化且实时流在跑时，`SetParams` 在下一推理块边界无中断生效。
///   判据见 `realtime_hot_params_changed`；明确拒绝不改在跑参数。
/// 结果未知时保留旧配置并标记未确认；下一次写 RVC 参数按原路径重发。路由非 rvc、
/// 没有实时流时只更新生效配置：文件任务保留启动快照。
/// 实时路由上 rvc 不可达时，不确认手动开关已生效。
pub(crate) fn apply_rvc_session_params_locked(
    state: &Mutex<State>,
    services: &Services,
    old: &RvcConfig,
    new: &RvcConfig,
) -> Result<(), (String, String)> {
    let hot_changed = realtime_hot_params_changed(old, new);
    // 文件任务只在 Direct 下启动（GPU 归文件期间 route set 只写 desired），
    // 且 rvc 在跑 file 流时下面的 stream_kind 也不匹配：route 与 kind 已覆盖，
    // 无需再看 gpu_owner。停服期间实时流已停或正在停，同样只更新生效配置。
    let unconfirmed = {
        let current = lock_state(state);
        if !current.services_active() || current.route_active() != Route::Rvc {
            return Ok(());
        }
        current.rvc_params_unconfirmed()
    };
    let restart = realtime_restart_changed(old, new)
        || unconfirmed == Some(RvcParamsUnconfirmed::Restart);
    if !restart && !hot_changed && unconfirmed.is_none() {
        return Ok(());
    }
    let status = match services.rvc_status() {
        Ok(status) => status,
        Err((code, reason)) if unconfirmed.is_some() => {
            return Err((code, format!("{RVC_SESSION_REASON}: cannot reconcile stream parameters: {reason}")));
        }
        Err((code, reason)) if old.manual_params != new.manual_params => {
            return Err((code, format!("{RVC_SESSION_REASON}: cannot confirm manual mode change: {reason}")));
        }
        Err(_) => {
            // 保留其他参数原有的不可达行为。
            lock_state(state).push_degraded(format!(
                "{RVC_SESSION_REASON}: rvc status unavailable; config updated, stream not verified"
            ));
            return Ok(());
        }
    };
    if status.state != "streaming" || status.stream_kind.as_deref() != Some("realtime") {
        lock_state(state).set_rvc_params_unconfirmed(None);
        return Ok(());
    }
    if !restart {
        return match services.set_rvc_params(new) {
            Ok(()) => {
                lock_state(state).set_rvc_params_unconfirmed(None);
                Ok(())
            }
            Err(error) => {
                if !matches!(&error, CallError::Remote(_)) {
                    lock_state(state).set_rvc_params_unconfirmed(Some((RvcParamsUnconfirmed::Hot, &error.describe())));
                }
                let (code, reason) = error.into_rejection();
                Err((code, format!("rvc set params: {reason}")))
            }
        };
    }
    let model_id = resolve_model_id(new, &status)?;

    if let Err(err) = stop_rvc_stream(services) {
        // 停流失败时流可能仍在（旧参）：Busy 视为已恢复。
        let (code, reason) = err.into_rejection();
        let original = format!("rvc stop stream: {reason}");
        return match start_rvc_stream(services, old, &model_id, true) {
            Ok(StartOutcome::Started) => {
                lock_state(state).set_rvc_params_unconfirmed(None);
                Err((code, original))
            }
            Ok(StartOutcome::Running) => Err((code, original)),
            Err(restore) => Err(restore_failure(
                state,
                RVC_SESSION_REASON,
                code,
                original,
                restore,
            )),
        };
    }
    // 已确认旧流结束；下面的新流由 StartStream 重新下发参数。
    lock_state(state).set_rvc_params_unconfirmed(None);
    match start_rvc_stream(services, new, &model_id, false) {
        Ok(_) => Ok(()),
        Err(err) => {
            let reply_unknown = !matches!(&err, CallError::Remote(_));
            let (code, reason) = err.into_rejection();
            let original = format!("rvc start with new params: {reason}");
            let restored = start_rvc_stream(services, old, &model_id, true);
            if reply_unknown && !matches!(&restored, Ok(StartOutcome::Started)) {
                // 新参可能已起流，SetParams 不能修复流缓冲结构。
                lock_state(state).set_rvc_params_unconfirmed(Some((RvcParamsUnconfirmed::Restart, &original)));
            }
            match restored {
                Ok(StartOutcome::Started) => Err((code, original)),
                Ok(StartOutcome::Running) => {
                    // 旧参恢复遇 Busy：流仍在跑，但 rvc 不回报其参数，
                    // 记录持久降级原因供 status 查询。
                    if !reply_unknown {
                        lock_state(state).push_degraded(format!(
                            "{RVC_SESSION_REASON}: recovery busy; running params unknown"
                        ));
                    }
                    Err((
                        code,
                        format!("{original}; restore busy, running params unknown"),
                    ))
                }
                Err(restore) => Err(restore_failure(
                    state,
                    RVC_SESSION_REASON,
                    code,
                    original,
                    restore,
                )),
            }
        }
    }
}

/// 决定流缓冲结构、须停流重起才生效的 `[rvc.realtime]` 旋钮是否变化。
fn realtime_restart_changed(old: &RvcConfig, new: &RvcConfig) -> bool {
    old.realtime.crossfade_ms != new.realtime.crossfade_ms
        || old.realtime.sola_search_ms != new.realtime.sola_search_ms
        || old.realtime.startup_delay_ms != new.realtime.startup_delay_ms
}

/// 可经 `SetParams` 块边界无中断生效的参数是否变化。
/// 关闭手动调参时只暂存 protect/rms_mix_rate，开启时随快照下发。
fn realtime_hot_params_changed(old: &RvcConfig, new: &RvcConfig) -> bool {
    old.manual_params != new.manual_params
        || old.pitch_shift != new.pitch_shift
        || old.index_rate != new.index_rate
        || old.f0_method != new.f0_method
        || old.realtime.skip_silence != new.realtime.skip_silence
        || (new.manual_params
            && (old.protect != new.protect || old.rms_mix_rate != new.rms_mix_rate))
}

/// 换模型降级原因前缀：记录与 status 查询共用一处定义。
const MODEL_USE_CONTEXT: &str = "rvc model use";

/// 实时/空闲换模型（SPEC-04 `model use <id>`）：采用断流切换
/// （StopStream→LoadModel→预设提交→StartStream），避免 8 GB 设备同时驻留双引擎
/// OOM，并支持跨采样率（40k/48k）重建 `StreamingRvc`。
/// `old` 是切换前的生效配置：所有失败路径都用它恢复旧模型与旧参数，目标预设
/// 参数只用于提交后的那一次起流。预设提交夹在 LoadModel 与 StartStream 之间
/// （SPEC-11 两步契约）；提交时流已停，`apply_rvc_session_params_locked` 只更新
/// 配置，成功路径因此只起一次流。起流失败先整体回退提交，再恢复旧流。
/// 返回切换前已加载的模型 id。调用方须已持 transition 锁。
pub(crate) fn switch_rvc_model_locked(
    state: &Mutex<State>,
    services: &Services,
    presets: &PresetManager,
    old: &Config,
    model_id: &str,
) -> Result<Option<String>, (String, String)> {
    if model_id.is_empty() {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "model_id must not be empty".to_string(),
        ));
    }
    if lock_state(state).gpu_owner() == Some(Activity::File) {
        return Err((
            ctl::CODE_BUSY.to_string(),
            "cannot switch realtime model while file job owns GPU".to_string(),
        ));
    }
    if lock_state(state).realtime_return_pending() {
        return Err((
            ctl::CODE_BUSY.to_string(),
            "realtime RVC lease is awaiting return".to_string(),
        ));
    }
    let status = services.rvc_status()?;
    let previous = status.model_id.clone();
    let was_realtime_streaming =
        status.state == "streaming" && status.stream_kind.as_deref() == Some("realtime");
    // 读校验在停流前：损坏预设不打断在跑的流，也不写任何基线。
    let resolution = presets.resolve_for_model_locked(model_id)?;

    if was_realtime_streaming {
        stop_rvc_stream(services).map_err(|err| err.into_rejection())?;
    }
    lock_state(state).set_rvc_params_unconfirmed(None);

    let handle = match services.load_model_handle(model_id) {
        Ok(handle) => handle,
        Err(err) => {
            let (code, reason) = err.into_rejection();
            return Err(restore_model_stream(
                state,
                services,
                &old.rvc,
                previous.as_deref(),
                was_realtime_streaming,
                code,
                reason,
            ));
        }
    };

    // LoadModel 成功才写基线与 applied；提交时流已停，不会二次起停。
    let (fresh, undo) = match presets.commit_model_switch_locked(model_id, resolution) {
        Ok(committed) => committed,
        Err((code, reason)) => {
            // 提交内部已回退它写下的基线；这里只恢复旧模型旧参数的流。
            return Err(restore_model_stream(
                state,
                services,
                &old.rvc,
                previous.as_deref(),
                was_realtime_streaming,
                code,
                format!("model use preset commit: {reason}"),
            ));
        }
    };

    if was_realtime_streaming {
        if let Err(err) = start_rvc_stream_with_handle(services, &fresh.rvc, handle, false) {
            let (code, reason) = err.into_rejection();
            // 基线与 applied 已落目标模型：先整体回退，再恢复旧流，
            // 否则留下「live 参数属目标模型、rvc 载旧模型」的错位。
            presets.rollback_model_switch_locked(undo);
            return Err(restore_model_stream(
                state,
                services,
                &old.rvc,
                previous.as_deref(),
                true,
                code,
                format!("model use start stream: {reason}"),
            ));
        }
    }
    Ok(previous)
}

/// 换模型失败后恢复旧模型与旧参数的实时流。`old` 必须是切换前的生效会话参数：
/// 用目标预设参数恢复会让旧模型跑新模型的音高。恢复失败记持久降级原因并组合
/// 进返回错误；恢复遇 Busy 说明流仍在跑但参数不确定，同样记录。
fn restore_model_stream(
    state: &Mutex<State>,
    services: &Services,
    old: &RvcConfig,
    previous: Option<&str>,
    was_realtime_streaming: bool,
    code: String,
    original: String,
) -> (String, String) {
    // 切换前没有实时流或没有已加载模型：无流可恢复，rvc 停在加载态/空闲。
    if !was_realtime_streaming {
        return (code, original);
    }
    let Some(prev) = previous else {
        return (code, original);
    };
    match start_rvc_stream(services, old, prev, true) {
        Ok(StartOutcome::Started) => (code, original),
        Ok(StartOutcome::Running) => {
            let reason = format!("{original}; restore busy, running params unknown");
            lock_state(state).push_degraded(format!("{MODEL_USE_CONTEXT}: {reason}"));
            (code, reason)
        }
        Err(restore) => restore_failure(state, MODEL_USE_CONTEXT, code, original, restore),
    }
}

fn restore_calibrate_mute(state: &Mutex<State>, services: &Services, saved_mute: bool) {
    match set_pre_mute(services, saved_mute) {
        Ok(()) => {
            let mut current = lock_state(state);
            current.clear_degraded_prefix(RVC_CALIBRATE_MUTE_RESTORE_REASON);
            current.patch_pre_status(|pre| pre.mute = saved_mute);
        }
        Err(err) => {
            lock_state(state).push_degraded(format!(
                "{RVC_CALIBRATE_MUTE_RESTORE_REASON} {}",
                err.describe()
            ));
        }
    }
}

/// 一键试音校准编排（`DAEMON_RVC_CALIBRATE` `0x012E`，SPEC-04）。
/// 调用方须已持 `services.transition()` 互斥锁；全程不修改 `State::mute`，
/// 也不写回 `mozart.toml`、`state.json`、`presets/default.toml` 或 `config.rvc`。
pub(crate) fn rvc_calibrate_locked(
    state: &Mutex<State>,
    services: &Services,
    config: &Config,
) -> Result<RvcCalibrateData, (String, String)> {
    rvc_calibrate_locked_with_timeout(state, services, config, RVC_CALIBRATE_TIMEOUT)
}

fn cleanup_temp_calibrate_models(
    state: &Mutex<State>,
    services: &Services,
    restore_tts: bool,
) {
    match unload_rvc_for_mode(state, services) {
        Ok(()) => {
            lock_state(state).clear_degraded_prefix("rvc calibrate unload:");
            if restore_tts {
                if let Err((code, reason)) = tts_load_model_for_mode(state, services) {
                    lock_state(state).push_degraded(format!(
                        "{RVC_CALIBRATE_TTS_RESTORE_REASON} {code}: {reason}"
                    ));
                }
            }
        }
        Err((code, reason)) => {
            lock_state(state).push_degraded(format!(
                "rvc calibrate unload: {code}: {reason}"
            ));
        }
    }
}

pub(crate) fn rvc_calibrate_locked_with_timeout(
    state: &Mutex<State>,
    services: &Services,
    config: &Config,
    calibrate_timeout: Duration,
) -> Result<RvcCalibrateData, (String, String)> {
    let (saved_mute, applied_mode) = {
        let current = lock_state(state);
        if current.is_shutting_down() {
            return Err((
                ctl::CODE_BUSY.to_string(),
                "daemon is shutting down".to_string(),
            ));
        }
        if current.model_import_active() {
            return Err((
                ctl::CODE_BUSY.to_string(),
                crate::model_import::IMPORT_IN_PROGRESS_REASON.to_string(),
            ));
        }
        current.ensure_services_active()?;
        if current.gpu_owner() == Some(Activity::File) {
            return Err((
                ctl::CODE_BUSY.to_string(),
                "cannot calibrate while file job owns GPU".to_string(),
            ));
        }
        if current.file_return_pending() {
            return Err((
                ctl::CODE_BUSY.to_string(),
                "file RVC lease is awaiting return".to_string(),
            ));
        }
        if current.realtime_return_pending() {
            return Err((
                ctl::CODE_BUSY.to_string(),
                "realtime RVC lease is awaiting return".to_string(),
            ));
        }
        if current
            .output_mode
            .as_ref()
            .is_some_and(|mode| mode.phase != OutputPhase::Applied)
        {
            return Err((
                ctl::CODE_BUSY.to_string(),
                "output mode transition is in progress".to_string(),
            ));
        }
        (
            current.mute(),
            current.output_mode.as_ref().and_then(|mode| mode.applied),
        )
    };

    let rvc_status = services.rvc_status()?;
    if rvc_status.stream_kind.as_deref() == Some("file") {
        return Err((
            ctl::CODE_BUSY.to_string(),
            "cannot calibrate while file stream is active".to_string(),
        ));
    }
    let loaded_model_id = rvc_status.model_id.clone().filter(|id| !id.is_empty());
    let is_idle = rvc_status.state == "idle" || loaded_model_id.is_none();
    let (saved_model_id, temp_loaded, restore_tts) = if !is_idle {
        (loaded_model_id.expect("checked non-empty"), false, false)
    } else if matches!(
        applied_mode,
        Some(OutputMode::Direct) | Some(OutputMode::Broadcast)
    ) && !config.rvc.model_id.is_empty()
    {
        let restore_tts = applied_mode == Some(OutputMode::Broadcast);
        if restore_tts {
            unload_tts_for_mode(state, services)?;
        }
        if let Err(err) = services.load_model(&config.rvc.model_id) {
            if restore_tts {
                if let Err((code, reason)) = tts_load_model_for_mode(state, services) {
                    lock_state(state).push_degraded(format!(
                        "{RVC_CALIBRATE_TTS_RESTORE_REASON} {code}: {reason}"
                    ));
                }
            }
            return Err(err);
        }
        (config.rvc.model_id.clone(), true, restore_tts)
    } else {
        return Err((
            ctl::CODE_NOT_LOADED.to_string(),
            "no model loaded".to_string(),
        ));
    };
    let was_realtime_streaming =
        rvc_status.state == "streaming" && rvc_status.stream_kind.as_deref() == Some("realtime");

    // Step 1: 确认 pre 处于非文件接收态并断言实时发送，再静音扬声器、等待淡出与采播稳定。
    let step1 = (|| -> Result<(), (String, String)> {
        let pre = services
            .pre_status()
            .map_err(|(_, reason)| (ctl::CODE_NOT_READY.to_string(), reason))?;
        if !pre.mode_asserted || pre.file_mode {
            services
                .pre_set_file_mode(false)
                .map_err(|(_, reason)| (ctl::CODE_NOT_READY.to_string(), format!("pre file mode: {reason}")))?;
        }
        set_pre_mute(services, true)
            .map_err(|err| (ctl::CODE_NOT_READY.to_string(), format!("pre mute: {}", err.describe())))?;
        Ok(())
    })();
    if let Err(err) = step1 {
        if temp_loaded {
            cleanup_temp_calibrate_models(state, services, restore_tts);
        }
        return Err(err);
    }
    std::thread::sleep(RVC_CALIBRATE_SETTLE);

    // Step 2: 实时流运行中先停流以释放 rvc-in.sock 与单推理线程；失败须无条件恢复静音。
    if was_realtime_streaming {
        if let Err(err) = stop_rvc_stream(services) {
            let desc = err.describe();
            let rejection = err.into_rejection();
            lock_state(state).record_realtime_return(Some(desc));
            restore_calibrate_mute(state, services, saved_mute);
            return Err(rejection);
        }
    }

    // Step 3: 有界单次超时调用 RVC_CALIBRATE。
    let result = services.rvc_calibrate(calibrate_timeout);

    // Step 4: 无论成功、远端拒绝还是超时，无条件恢复实时流（若 Step 2 曾停流）、原静音状态与显存互斥布局。
    if was_realtime_streaming {
        match start_rvc_stream(services, &config.rvc, &saved_model_id, false) {
            Ok(_) => {
                let mut current = lock_state(state);
                current.clear_degraded_prefix(RVC_CALIBRATE_STREAM_RESTORE_REASON);
                current.confirm_realtime_lease();
            }
            Err(err) => {
                let desc = err.describe();
                let mut current = lock_state(state);
                current.record_realtime_return(Some(desc.clone()));
                current.push_degraded(format!("{RVC_CALIBRATE_STREAM_RESTORE_REASON} {desc}"));
            }
        }
    }
    restore_calibrate_mute(state, services, saved_mute);
    if temp_loaded {
        cleanup_temp_calibrate_models(state, services, restore_tts);
    }
    result
}

/// 恢复失败：组合原始错误与恢复错误，并留可查询的持久降级原因。
/// `context` 标明编排来源（会话参数写入 / 换模型），status 据此区分。
fn restore_failure(
    state: &Mutex<State>,
    context: &str,
    code: String,
    original: String,
    restore: CallError,
) -> (String, String) {
    let reason = format!(
        "{original}; restore with old params: {}",
        restore.describe()
    );
    lock_state(state).push_degraded(format!("{context}: {reason}"));
    (code, reason)
}

fn validate_dsp_echo(
    data: serde_json::Value,
    expected: &mozart_core::config::PreDspConfig,
) -> Result<(), (String, String)> {
    let echoed: ctl::schema::DspSetRequest = serde_json::from_value(data).map_err(|err| {
        (
            ctl::CODE_INTERNAL.to_string(),
            format!("pre SetDsp invalid echo: {err}"),
        )
    })?;
    if (echoed.denoise, echoed.gate, echoed.agc, echoed.limiter)
        != (
            expected.denoise,
            expected.gate,
            expected.agc,
            expected.limiter,
        )
    {
        return Err((
            ctl::CODE_INTERNAL.to_string(),
            "pre SetDsp echo differs from request".to_string(),
        ));
    }
    Ok(())
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DenoiseEcho {
    enabled: bool,
    backend: mozart_core::denoise::DenoiseBackend,
}

fn validate_denoise_echo(
    data: serde_json::Value,
    expected_enabled: Option<bool>,
    expected_backend: Option<mozart_core::denoise::DenoiseBackend>,
) -> Result<(bool, mozart_core::denoise::DenoiseBackend), (String, String)> {
    let echoed: DenoiseEcho = serde_json::from_value(data).map_err(|err| {
        (
            ctl::CODE_INTERNAL.to_string(),
            format!("pre SetDenoise invalid echo: {err}"),
        )
    })?;
    if expected_enabled.is_some_and(|expected| echoed.enabled != expected)
        || expected_backend.is_some_and(|expected| echoed.backend != expected)
    {
        return Err((
            ctl::CODE_INTERNAL.to_string(),
            "pre SetDenoise echo differs from request".to_string(),
        ));
    }
    Ok((echoed.enabled, echoed.backend))
}

fn validate_aec_echo(
    data: serde_json::Value,
    expected: &mozart_core::config::PreAecConfig,
) -> Result<(), (String, String)> {
    let echoed: ctl::schema::AecSetRequest = serde_json::from_value(data).map_err(|err| {
        (
            ctl::CODE_INTERNAL.to_string(),
            format!("pre SetAec invalid echo: {err}"),
        )
    })?;
    if echoed.enabled != expected.enabled {
        return Err((
            ctl::CODE_INTERNAL.to_string(),
            "pre SetAec echo differs from request".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denoise_echo_requires_matching_enabled_and_backend() {
        use mozart_core::denoise::DenoiseBackend;
        assert_eq!(
            validate_denoise_echo(
                serde_json::json!({"enabled": true, "backend": "wola"}),
                Some(true),
                Some(DenoiseBackend::Wola),
            )
            .unwrap(),
            (true, DenoiseBackend::Wola)
        );
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"enabled": false, "backend": "wola"}),
            serde_json::json!({"enabled": true, "backend": "ulunas"}),
            serde_json::json!({"enabled": true, "backend": "unknown"}),
            serde_json::json!({"enabled": true, "backend": "wola", "extra": true}),
        ] {
            let (code, reason) =
                validate_denoise_echo(invalid, Some(true), Some(DenoiseBackend::Wola))
                    .unwrap_err();
            assert_eq!(code, ctl::CODE_INTERNAL);
            assert!(reason.contains("echo"));
        }
    }

    #[test]
    fn dsp_echo_requires_all_boolean_fields_and_exact_requested_values() {
        let expected = mozart_core::config::PreDspConfig::default();
        assert!(validate_dsp_echo(
            serde_json::json!({"denoise":true,"gate":false,"agc":false,"limiter":false}),
            &expected
        )
        .is_ok());
        for invalid in [
            serde_json::json!({"denoise":true}),
            serde_json::json!({"denoise":"true","gate":false,"agc":false,"limiter":false}),
            serde_json::json!({"denoise":false,"gate":false,"agc":false,"limiter":false}),
            serde_json::json!({"denoise":true,"gate":false,"agc":false,"limiter":false,"extra":true}),
        ] {
            let (code, reason) = validate_dsp_echo(invalid, &expected).unwrap_err();
            assert_eq!(code, ctl::CODE_INTERNAL);
            assert!(reason.contains("echo"));
        }
    }

    #[test]
    fn aec_echo_requires_exact_boolean_match() {
        let expected = mozart_core::config::PreAecConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(validate_aec_echo(serde_json::json!({"enabled": true}), &expected).is_ok());
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"enabled": "true"}),
            serde_json::json!({"enabled": false}),
            serde_json::json!({"enabled": true, "extra": true}),
        ] {
            let (code, reason) = validate_aec_echo(invalid, &expected).unwrap_err();
            assert_eq!(code, ctl::CODE_INTERNAL);
            assert!(reason.contains("echo"));
        }
    }

    #[test]
    fn old_streaming_snapshot_cannot_reopen_confirmed_lease() {
        use std::sync::Arc;

        let dir = crate::file::testutil::temp_dir("stale-rvc-poll");
        let mut config = Config::default();
        config.daemon.run_dir = dir.clone();
        config.daemon.rpc_timeout_ms = 300;
        let shared = SharedConfig::new(config.clone());
        let services = Arc::new(Services::new(&shared));
        let state = Arc::new(Mutex::new(State::new()));
        let presets = PresetManager::new(
            shared,
            state.clone(),
            services.clone(),
            Arc::new(Mutex::new(
                crate::state_file::StateFile::load(dir.join("state.json")).unwrap(),
            )),
            None,
            Arc::new(Mutex::new(())),
        );
        let loaded = json!({"state":"loaded","model_id":"demo","capabilities":[],
            "frames_in":0,"frames_out":0,"frames_dropped":0,"blocks":0,"queue_depth":0});
        let mut stale: RvcStatus = serde_json::from_value(loaded.clone()).unwrap();
        stale.state = "streaming".into();
        stale.stream_kind = Some("realtime".into());
        let listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        listener.listen(1).unwrap();
        let peer = std::thread::spawn(move || {
            let timeout = Duration::from_secs(2);
            listener.wait_readable(Some(timeout)).unwrap();
            let conn = listener.accept().unwrap();
            for (expected, data) in [(ctl::RVC_HELLO, json!({})), (ctl::RVC_GET_STATUS, loaded)] {
                let msg = conn.recv(Some(timeout)).unwrap();
                let type_ = msg.header.type_;
                assert_eq!(type_, expected);
                conn.send(
                    type_,
                    msg.header.request_id,
                    &mozart_core::ctl::schema::ok_body(data),
                )
                .unwrap();
            }
            // Closing after the fresh status would make an unnecessary StopStream fail.
        });
        let _transition = services.transition();
        let mut degraded = Vec::new();
        reconcile(
            &state,
            &services,
            &config,
            &presets,
            None,
            Some(&stale),
            None,
            &mut degraded,
        );
        peer.join().unwrap();
        assert!(degraded.is_empty(), "{degraded:?}");
        assert!(lock_state(&state).gpu_owner().is_none());
        assert!(lock_state(&state).status().degraded.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// core 新增 RVC 运行时键但 daemon 未实现编排时返回错误，不 panic 控制线程。
    #[test]
    fn merge_session_key_rejects_unknown_key_without_panicking() {
        let old = RvcConfig::default();
        let fresh = RvcConfig::default();
        let (code, reason) = merge_session_key("rvc.future_key", &old, &fresh).unwrap_err();
        assert_eq!(code, ctl::CODE_INTERNAL);
        assert!(reason.contains("rvc.future_key"), "{reason}");
    }

    #[test]
    fn pre_aec_degraded_reports_only_enabled_error() {
        let base = json!({
            "state": "running",
            "route": "direct",
            "mute": false,
            "capture_device": "cap",
            "playback_device": "play",
            "frames_captured": 0,
            "frames_played": 0,
            "frames_dropped": 0,
            "queue_depth": 0,
            "consumer_drops": {},
            "last_error": null,
            "version": "test"
        });
        let make = |enabled: bool, last_error: Option<&str>| -> PreStatus {
            let mut v = base.clone();
            v["aec"] = json!({
                "enabled": enabled,
                "backend": "unavailable",
                "active": false,
                "delay_ms": null,
                "erle_db": null,
                "ref_dropped": 0,
                "ref_underruns": 0,
                "resets": 0,
                "capture_clips": 0,
                "last_error": last_error
            });
            serde_json::from_value(v).unwrap()
        };

        let mut degraded = Vec::new();
        pre_aec_degraded(&make(false, Some("ignored when disabled")), &mut degraded);
        pre_aec_degraded(&make(true, None), &mut degraded);
        assert!(degraded.is_empty(), "{degraded:?}");

        pre_aec_degraded(&make(true, Some("backend unavailable")), &mut degraded);
        assert_eq!(degraded, vec!["pre aec: backend unavailable".to_string()]);
    }

    fn make_calibrate_fixture(
        tag: &str,
        rpc_timeout_ms: u64,
    ) -> (PathBuf, Config, std::sync::Arc<Services>, std::sync::Arc<Mutex<State>>, PresetManager) {
        use std::sync::Arc;
        let dir = crate::file::testutil::temp_dir(tag);
        let mut config = Config::default();
        config.daemon.run_dir = dir.clone();
        config.daemon.rpc_timeout_ms = rpc_timeout_ms;
        config.rvc.model_id = "demo".to_string();
        config.rvc.pitch_shift = 2;
        config.rvc.index_rate = 0.7;
        let shared = SharedConfig::new(config.clone());
        let services = Arc::new(Services::new(&shared));
        let state = Arc::new(Mutex::new(State::new()));
        let presets = PresetManager::new(
            shared,
            state.clone(),
            services.clone(),
            Arc::new(Mutex::new(
                crate::state_file::StateFile::load(dir.join("state.json")).unwrap(),
            )),
            None,
            Arc::new(Mutex::new(())),
        );
        (dir, config, services, state, presets)
    }

    fn sample_calibrate_data() -> serde_json::Value {
        json!({
            "pitch_shift": -3,
            "index_rate": 0.5,
            "protect": 0.15,
            "rms_mix_rate": 0.25,
            "diagnostics": {
                "user_median_f0_hz": 185.0,
                "target_f0_hz": 228.0,
                "voiced_frames": 158,
                "voiced_duration_s": 1.58,
                "input_peak_dbfs": -2.4,
                "noise_floor_dbfs": -49.6,
                "snr_db": 26.3,
                "has_index": true
            }
        })
    }

    fn sample_pre_status_json(mute: bool, file_mode: bool, mode_asserted: bool) -> serde_json::Value {
        json!({
            "state": "ok",
            "route": "direct",
            "mute": mute,
            "capture_device": "cap",
            "playback_device": "play",
            "frames_captured": 0,
            "frames_played": 0,
            "frames_dropped": 0,
            "queue_depth": 0,
            "consumer_drops": {},
            "speaker_state": "realtime",
            "tts_frames_played": 0,
            "file_mode": file_mode,
            "mode_asserted": mode_asserted,
            "startup_id": "pre-unit-1",
            "last_error": null,
            "version": "0.1.0"
        })
    }

    fn sample_rvc_status_json(state: &str, model_id: Option<&str>, stream_kind: Option<&str>) -> serde_json::Value {
        json!({
            "state": state,
            "model_id": model_id,
            "capabilities": ["realtime", "file"],
            "stream_kind": stream_kind,
            "frames_in": 0,
            "frames_out": 0,
            "frames_dropped": 0,
            "blocks": 0,
            "queue_depth": 0
        })
    }

    #[test]
    fn rvc_calibrate_production_timeout_is_15_seconds() {
        assert_eq!(RVC_CALIBRATE_TIMEOUT, Duration::from_millis(15_000));
    }

    #[test]
    fn call_ok_with_timeout_uses_caller_recv_budget_and_resets_conn_on_timeout() {
        let (dir, config, services, _state, _presets) =
            make_calibrate_fixture("link-timeout", 100);
        let listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        listener.listen(4).unwrap();
        let peer = std::thread::spawn(move || {
            let io_timeout = Duration::from_secs(2);
            // Connection 1: HELLO -> slow RVC_CALIBRATE (250ms, fits 600ms) -> timed-out RVC_CALIBRATE (350ms, exceeds 80ms)
            let conn1 = listener.accept().unwrap();
            let hello = conn1.recv(Some(io_timeout)).unwrap();
            assert_eq!({ hello.header.type_ }, ctl::RVC_HELLO);
            conn1
                .send(
                    ctl::RVC_HELLO,
                    hello.header.request_id,
                    &ctl::schema::ok_body(json!({})),
                )
                .unwrap();

            let msg1 = conn1.recv(Some(io_timeout)).unwrap();
            assert_eq!({ msg1.header.type_ }, ctl::RVC_CALIBRATE);
            std::thread::sleep(Duration::from_millis(250));
            conn1
                .send(
                    ctl::RVC_CALIBRATE,
                    msg1.header.request_id,
                    &ctl::schema::ok_body(sample_calibrate_data()),
                )
                .unwrap();

            let msg2 = conn1.recv(Some(io_timeout)).unwrap();
            assert_eq!({ msg2.header.type_ }, ctl::RVC_CALIBRATE);
            let late_conn = conn1;
            let late_id = msg2.header.request_id;
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                let _ = late_conn.send(
                    ctl::RVC_CALIBRATE,
                    late_id,
                    &ctl::schema::ok_body(sample_calibrate_data()),
                );
            });

            // Connection 2: after timeout reset conn = None, next call must reconnect cleanly.
            let conn2 = listener.accept().unwrap();
            let hello2 = conn2.recv(Some(io_timeout)).unwrap();
            assert_eq!({ hello2.header.type_ }, ctl::RVC_HELLO);
            conn2
                .send(
                    ctl::RVC_HELLO,
                    hello2.header.request_id,
                    &ctl::schema::ok_body(json!({})),
                )
                .unwrap();
            let status_msg = conn2.recv(Some(io_timeout)).unwrap();
            assert_eq!({ status_msg.header.type_ }, ctl::RVC_GET_STATUS);
            conn2
                .send(
                    ctl::RVC_GET_STATUS,
                    status_msg.header.request_id,
                    &ctl::schema::ok_body(sample_rvc_status_json("loaded", Some("demo"), None)),
                )
                .unwrap();
        });

        let data = services
            .rvc_calibrate(Duration::from_millis(600))
            .expect("250ms reply must succeed inside 600ms timeout despite 100ms rpc_timeout_ms");
        assert_eq!(data.pitch_shift, -3);

        let (code, reason) = services
            .rvc_calibrate(Duration::from_millis(80))
            .expect_err("300ms reply must time out inside 80ms budget");
        assert_eq!(code, ctl::CODE_INTERNAL);
        assert!(reason.contains("timed out"), "{reason}");

        let status = services
            .rvc_status()
            .expect("subsequent call after timeout must reconnect cleanly");
        assert_eq!(status.model_id.as_deref(), Some("demo"));

        peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rvc_calibrate_locked_admission_checks_reject_invalid_states() {
        let (dir, config, services, state, _presets) =
            make_calibrate_fixture("cal-admission", 200);
        let _transition = services.transition();

        // shutting_down -> Busy
        {
            let mut s = lock_state(&state);
            s.begin_shutdown();
        }
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_BUSY);

        // Fresh state for remaining checks
        let state = std::sync::Arc::new(Mutex::new(State::new()));

        // model_import_active -> Busy
        lock_state(&state).set_model_import_active(true);
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_BUSY);
        lock_state(&state).set_model_import_active(false);

        // !services_active -> NotReady
        lock_state(&state).set_services_active(false);
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_NOT_READY);
        lock_state(&state).set_services_active(true);

        // gpu_owner == File -> Busy
        lock_state(&state).claim_gpu_file();
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_BUSY);

        // file_return_pending -> Busy
        lock_state(&state).record_file_return_pending("pending".into());
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_BUSY);
        lock_state(&state).release_gpu_file();

        // realtime_return_pending -> Busy
        lock_state(&state).record_realtime_return(Some("pending".into()));
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_BUSY);
        lock_state(&state).record_realtime_return(None);

        // transitional output_mode -> Busy
        lock_state(&state).output_mode = Some(ctl::schema::OutputModeStatus {
            requested: ctl::schema::OutputMode::Broadcast,
            applied: None,
            phase: OutputPhase::ClosingSpeech,
            last_error: None,
        });
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_BUSY);
        lock_state(&state).output_mode = None;

        // rvc unreachable -> NotReady
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_NOT_READY);

        // rvc idle / file stream -> NotLoaded / Busy
        let listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        listener.listen(2).unwrap();
        let peer = std::thread::spawn(move || {
            let io_timeout = Duration::from_secs(2);
            let conn = listener.accept().unwrap();
            let hello = conn.recv(Some(io_timeout)).unwrap();
            conn.send(ctl::RVC_HELLO, hello.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            let m1 = conn.recv(Some(io_timeout)).unwrap();
            conn.send(ctl::RVC_GET_STATUS, m1.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("idle", None, None))).unwrap();

            let m2 = conn.recv(Some(io_timeout)).unwrap();
            conn.send(ctl::RVC_GET_STATUS, m2.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("streaming", Some("demo"), Some("file")))).unwrap();
        });
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_NOT_LOADED);
        let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_BUSY);
        peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rvc_calibrate_locked_pre_mode_assert_guard_and_step1_order() {
        let (dir, config, services, state, _presets) =
            make_calibrate_fixture("cal-pre-guard", 300);
        lock_state(&state).commit_mute(true);
        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(2).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(2).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = rvc_listener.accept().unwrap();
            for (expected, data) in [
                (ctl::RVC_HELLO, json!({})),
                (ctl::RVC_GET_STATUS, sample_rvc_status_json("loaded", Some("demo"), None)),
                (ctl::RVC_CALIBRATE, sample_calibrate_data()),
            ] {
                let msg = conn.recv(Some(t)).unwrap();
                assert_eq!({ msg.header.type_ }, expected);
                conn.send(expected, msg.header.request_id, &ctl::schema::ok_body(data)).unwrap();
            }
        });
        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            assert_eq!({ h.header.type_ }, ctl::PRE_HELLO);
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            // 1. PRE_GET_STATUS reports mode_asserted = false
            let st = conn.recv(Some(t)).unwrap();
            assert_eq!({ st.header.type_ }, ctl::PRE_GET_STATUS);
            conn.send(ctl::PRE_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_pre_status_json(true, false, false))).unwrap();

            // 2. Must send PRE_SET_FILE_MODE(false) BEFORE PRE_SET_MUTE(true)
            let fm = conn.recv(Some(t)).unwrap();
            assert_eq!({ fm.header.type_ }, ctl::PRE_SET_FILE_MODE);
            let fm_body: serde_json::Value = serde_json::from_slice(&fm.body).unwrap();
            assert_eq!(fm_body["active"], json!(false));
            conn.send(ctl::PRE_SET_FILE_MODE, fm.header.request_id, &ctl::schema::ok_body(json!({"active": false}))).unwrap();

            // 3. PRE_SET_MUTE(true)
            let m1 = conn.recv(Some(t)).unwrap();
            assert_eq!({ m1.header.type_ }, ctl::PRE_SET_MUTE);
            assert_eq!(serde_json::from_slice::<Value>(&m1.body).unwrap()["mute"], json!(true));
            conn.send(ctl::PRE_SET_MUTE, m1.header.request_id, &ctl::schema::ok_body(json!({"mute": true}))).unwrap();

            // 4. PRE_SET_MUTE(saved_mute = true)
            let m2 = conn.recv(Some(t)).unwrap();
            assert_eq!({ m2.header.type_ }, ctl::PRE_SET_MUTE);
            assert_eq!(serde_json::from_slice::<Value>(&m2.body).unwrap()["mute"], json!(true));
            conn.send(ctl::PRE_SET_MUTE, m2.header.request_id, &ctl::schema::ok_body(json!({"mute": true}))).unwrap();
        });

        let _transition = services.transition();
        let data = rvc_calibrate_locked(&state, &services, &config).unwrap();
        assert_eq!(data.pitch_shift, -3);
        assert!(lock_state(&state).mute(), "State::mute must remain untouched");
        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rvc_calibrate_locked_stop_stream_failure_marks_realtime_return_and_restores_mute() {
        let (dir, config, services, state, _presets) =
            make_calibrate_fixture("cal-stop-fail", 300);
        // saved_mute = false
        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(2).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(2).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = rvc_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st = conn.recv(Some(t)).unwrap();
            assert_eq!({ st.header.type_ }, ctl::RVC_GET_STATUS);
            conn.send(ctl::RVC_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("streaming", Some("demo"), Some("realtime")))).unwrap();
            let stop = conn.recv(Some(t)).unwrap();
            assert_eq!({ stop.header.type_ }, ctl::RVC_STOP_STREAM);
            conn.send(ctl::RVC_STOP_STREAM, stop.header.request_id, &ctl::schema::error_body(ctl::CODE_BUSY, "stop rejected")).unwrap();
            // Must NOT send RVC_CALIBRATE or RVC_START_STREAM after stop failure
            assert!(conn.recv(Some(Duration::from_millis(120))).is_err());
        });
        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_pre_status_json(false, false, true))).unwrap();
            let m1 = conn.recv(Some(t)).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&m1.body).unwrap()["mute"], json!(true));
            conn.send(ctl::PRE_SET_MUTE, m1.header.request_id, &ctl::schema::ok_body(json!({"mute": true}))).unwrap();
            // Must unconditionally restore mute to saved_mute = false even on StopStream failure
            let m2 = conn.recv(Some(t)).unwrap();
            assert_eq!({ m2.header.type_ }, ctl::PRE_SET_MUTE);
            assert_eq!(serde_json::from_slice::<Value>(&m2.body).unwrap()["mute"], json!(false));
            conn.send(ctl::PRE_SET_MUTE, m2.header.request_id, &ctl::schema::ok_body(json!({"mute": false}))).unwrap();
        });

        let _transition = services.transition();
        let (code, reason) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
        assert_eq!(code, ctl::CODE_BUSY);
        assert!(reason.contains("stop rejected"), "{reason}");
        assert!(lock_state(&state).realtime_return_pending());
        assert!(!lock_state(&state).mute());
        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rvc_calibrate_locked_restores_mute_and_stream_on_timeout_and_records_degraded_on_mute_restore_fail() {
        let (dir, config, services, state, presets) =
            make_calibrate_fixture("cal-timeout-mute-fail", 250);
        lock_state(&state).commit_mute(true);
        lock_state(&state).commit_route(Route::Rvc);

        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(4).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(4).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn1 = rvc_listener.accept().unwrap();
            let h = conn1.recv(Some(t)).unwrap();
            conn1.send(ctl::RVC_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            let st = conn1.recv(Some(t)).unwrap();
            assert_eq!({ st.header.type_ }, ctl::RVC_GET_STATUS);
            conn1.send(ctl::RVC_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("streaming", Some("demo"), Some("realtime")))).unwrap();

            let stop = conn1.recv(Some(t)).unwrap();
            assert_eq!({ stop.header.type_ }, ctl::RVC_STOP_STREAM);
            conn1.send(ctl::RVC_STOP_STREAM, stop.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            // Sleep past calibrate_timeout (100ms), then drop conn1
            let cal = conn1.recv(Some(t)).unwrap();
            assert_eq!({ cal.header.type_ }, ctl::RVC_CALIBRATE);
            std::thread::sleep(Duration::from_millis(180));
            drop(conn1);

            // Step 4 reconnects to restore stream (RVC_LOAD_MODEL + RVC_START_STREAM)
            let conn2 = rvc_listener.accept().unwrap();
            let h2 = conn2.recv(Some(t)).unwrap();
            conn2.send(ctl::RVC_HELLO, h2.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let load = conn2.recv(Some(t)).unwrap();
            assert_eq!({ load.header.type_ }, ctl::RVC_LOAD_MODEL);
            assert_eq!(serde_json::from_slice::<Value>(&load.body).unwrap()["model_id"], json!("demo"));
            conn2.send(ctl::RVC_LOAD_MODEL, load.header.request_id, &ctl::schema::ok_body(json!({"model_handle": 7}))).unwrap();
            let start = conn2.recv(Some(t)).unwrap();
            assert_eq!({ start.header.type_ }, ctl::RVC_START_STREAM);
            let start_body: Value = serde_json::from_slice(&start.body).unwrap();
            assert_eq!(start_body["kind"], json!("realtime"));
            assert_eq!(start_body["pitch_shift"], json!(2));
            conn2.send(ctl::RVC_START_STREAM, start.header.request_id, &ctl::schema::ok_body(json!({"stream_kind": "realtime"}))).unwrap();

            // Poller tick: RVC_GET_STATUS reports streaming
            let p_st = conn2.recv(Some(t)).unwrap();
            assert_eq!({ p_st.header.type_ }, ctl::RVC_GET_STATUS);
            conn2.send(ctl::RVC_GET_STATUS, p_st.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("streaming", Some("demo"), Some("realtime")))).unwrap();
        });

        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_pre_status_json(true, false, true))).unwrap();
            let m1 = conn.recv(Some(t)).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&m1.body).unwrap()["mute"], json!(true));
            conn.send(ctl::PRE_SET_MUTE, m1.header.request_id, &ctl::schema::ok_body(json!({"mute": true}))).unwrap();
            // Step 4 mute restore fails!
            let m2 = conn.recv(Some(t)).unwrap();
            assert_eq!({ m2.header.type_ }, ctl::PRE_SET_MUTE);
            assert_eq!(serde_json::from_slice::<Value>(&m2.body).unwrap()["mute"], json!(true));
            conn.send(ctl::PRE_SET_MUTE, m2.header.request_id, &ctl::schema::error_body(ctl::CODE_NOT_READY, "simulated pre mute failure")).unwrap();

            // Poller tick observes pre.mute == false (stale/restarted), reconciles pre mode + mute back to saved_mute = true
            let p_st = conn.recv(Some(t)).unwrap();
            assert_eq!({ p_st.header.type_ }, ctl::PRE_GET_STATUS);
            let mut pre_json = sample_pre_status_json(false, false, true);
            pre_json["route"] = json!("rvc");
            conn.send(ctl::PRE_GET_STATUS, p_st.header.request_id, &ctl::schema::ok_body(pre_json)).unwrap();
            let p_fm = conn.recv(Some(t)).unwrap();
            assert_eq!({ p_fm.header.type_ }, ctl::PRE_SET_FILE_MODE);
            conn.send(ctl::PRE_SET_FILE_MODE, p_fm.header.request_id, &ctl::schema::ok_body(json!({"active": false}))).unwrap();
            let p_mute = conn.recv(Some(t)).unwrap();
            assert_eq!({ p_mute.header.type_ }, ctl::PRE_SET_MUTE);
            assert_eq!(serde_json::from_slice::<Value>(&p_mute.body).unwrap()["mute"], json!(true));
            conn.send(ctl::PRE_SET_MUTE, p_mute.header.request_id, &ctl::schema::ok_body(json!({"mute": true}))).unwrap();
        });

        let (code, reason) = {
            let _transition = services.transition();
            rvc_calibrate_locked_with_timeout(&state, &services, &config, Duration::from_millis(100))
                .unwrap_err()
        };
        assert_eq!(code, ctl::CODE_INTERNAL);
        assert!(reason.contains("timed out"), "{reason}");
        assert!(lock_state(&state).mute(), "State::mute must stay true");
        assert!(
            lock_state(&state)
                .status()
                .degraded
                .iter()
                .any(|d| d.starts_with(RVC_CALIBRATE_MUTE_RESTORE_REASON)),
            "expected mute restore degraded reason: {:?}",
            lock_state(&state).status().degraded
        );

        // Run one poll() tick: must converge pre.mute back to true, clear RVC_CALIBRATE_MUTE_RESTORE_REASON,
        // and keep Route::Rvc GPU owner as Realtime without calling StopStream.
        poll(&state, &services, &config, &presets);
        let status = lock_state(&state).status();
        assert!(
            !status
                .degraded
                .iter()
                .any(|d| d.starts_with(RVC_CALIBRATE_MUTE_RESTORE_REASON)),
            "poll() convergence must clear RVC_CALIBRATE_MUTE_RESTORE_REASON: {:?}",
            status.degraded
        );
        assert_eq!(status.arbiter.gpu.owner, Some(Activity::Realtime));
        assert!(!lock_state(&state).realtime_return_pending());

        // finalize_services_stopped clears BUSINESS_LIFECYCLE_REASONS including RVC_CALIBRATE_MUTE_RESTORE_REASON.
        lock_state(&state).push_degraded(format!(
            "{RVC_CALIBRATE_MUTE_RESTORE_REASON} pre unreachable"
        ));
        lock_state(&state).finalize_services_stopped();
        assert!(
            !lock_state(&state)
                .status()
                .degraded
                .iter()
                .any(|d| d.starts_with(RVC_CALIBRATE_MUTE_RESTORE_REASON)),
            "finalize_services_stopped must clear mute restore degraded reason"
        );

        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rvc_calibrate_locked_start_stream_restore_failure_marks_realtime_return_and_degraded() {
        let (dir, config, services, state, _presets) =
            make_calibrate_fixture("cal-start-restore-fail", 300);
        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(2).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(2).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = rvc_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            let st = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("streaming", Some("demo"), Some("realtime")))).unwrap();

            let stop = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_STOP_STREAM, stop.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            let cal = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_CALIBRATE, cal.header.request_id, &ctl::schema::ok_body(sample_calibrate_data())).unwrap();

            let load = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_LOAD_MODEL, load.header.request_id, &ctl::schema::ok_body(json!({"model_handle": 1}))).unwrap();

            let start = conn.recv(Some(t)).unwrap();
            assert_eq!({ start.header.type_ }, ctl::RVC_START_STREAM);
            conn.send(ctl::RVC_START_STREAM, start.header.request_id, &ctl::schema::error_body(ctl::CODE_INFERENCE_FAILED, "restart failed")).unwrap();
        });

        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_pre_status_json(false, false, true))).unwrap();
            let m1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_SET_MUTE, m1.header.request_id, &ctl::schema::ok_body(json!({"mute": true}))).unwrap();
            let m2 = conn.recv(Some(t)).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&m2.body).unwrap()["mute"], json!(false));
            conn.send(ctl::PRE_SET_MUTE, m2.header.request_id, &ctl::schema::ok_body(json!({"mute": false}))).unwrap();
        });

        let _transition = services.transition();
        let data = rvc_calibrate_locked(&state, &services, &config)
            .expect("calibration result succeeds even if Step 4 StartStream restore fails");
        assert_eq!(data.pitch_shift, -3);
        let status = lock_state(&state).status();
        assert!(lock_state(&state).realtime_return_pending());
        assert!(
            status
                .degraded
                .iter()
                .any(|d| d.starts_with(RVC_CALIBRATE_STREAM_RESTORE_REASON)),
            "expected stream restore degraded reason: {:?}",
            status.degraded
        );
        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rvc_calibrate_locked_clears_stale_pre_file_mode_before_muting() {
        let (dir, config, services, state, _presets) =
            make_calibrate_fixture("cal-pre-file-mode", 300);
        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(2).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(2).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = rvc_listener.accept().unwrap();
            for (expected, data) in [
                (ctl::RVC_HELLO, json!({})),
                (ctl::RVC_GET_STATUS, sample_rvc_status_json("loaded", Some("demo"), None)),
                (ctl::RVC_CALIBRATE, sample_calibrate_data()),
            ] {
                let msg = conn.recv(Some(t)).unwrap();
                assert_eq!({ msg.header.type_ }, expected);
                conn.send(expected, msg.header.request_id, &ctl::schema::ok_body(data)).unwrap();
            }
        });
        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            // mode_asserted = true, file_mode = true -> must send PRE_SET_FILE_MODE(false) before PRE_SET_MUTE(true)
            let st = conn.recv(Some(t)).unwrap();
            assert_eq!({ st.header.type_ }, ctl::PRE_GET_STATUS);
            conn.send(
                ctl::PRE_GET_STATUS,
                st.header.request_id,
                &ctl::schema::ok_body(sample_pre_status_json(false, true, true)),
            )
            .unwrap();

            let fm = conn.recv(Some(t)).unwrap();
            assert_eq!({ fm.header.type_ }, ctl::PRE_SET_FILE_MODE);
            assert_eq!(serde_json::from_slice::<Value>(&fm.body).unwrap()["active"], json!(false));
            conn.send(
                ctl::PRE_SET_FILE_MODE,
                fm.header.request_id,
                &ctl::schema::ok_body(json!({"active": false})),
            )
            .unwrap();

            let m1 = conn.recv(Some(t)).unwrap();
            assert_eq!({ m1.header.type_ }, ctl::PRE_SET_MUTE);
            assert_eq!(serde_json::from_slice::<Value>(&m1.body).unwrap()["mute"], json!(true));
            conn.send(
                ctl::PRE_SET_MUTE,
                m1.header.request_id,
                &ctl::schema::ok_body(json!({"mute": true})),
            )
            .unwrap();

            let m2 = conn.recv(Some(t)).unwrap();
            assert_eq!({ m2.header.type_ }, ctl::PRE_SET_MUTE);
            assert_eq!(serde_json::from_slice::<Value>(&m2.body).unwrap()["mute"], json!(false));
            conn.send(
                ctl::PRE_SET_MUTE,
                m2.header.request_id,
                &ctl::schema::ok_body(json!({"mute": false})),
            )
            .unwrap();
        });

        let _transition = services.transition();
        let data = rvc_calibrate_locked(&state, &services, &config).unwrap();
        assert_eq!(data.pitch_shift, -3);
        assert!(!lock_state(&state).mute());
        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn calibrate_mute_restore_failure_retains_reason_when_pre_down_and_clears_on_stop() {
        let (dir, config, services, state, presets) =
            make_calibrate_fixture("cal-mute-down-stop", 250);
        lock_state(&state).commit_mute(true);
        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(2).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(2).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = rvc_listener.accept().unwrap();
            for (expected, data) in [
                (ctl::RVC_HELLO, json!({})),
                (ctl::RVC_GET_STATUS, sample_rvc_status_json("loaded", Some("demo"), None)),
                (ctl::RVC_CALIBRATE, sample_calibrate_data()),
                (ctl::RVC_GET_STATUS, sample_rvc_status_json("loaded", Some("demo"), None)),
            ] {
                let msg = conn.recv(Some(t)).unwrap();
                assert_eq!({ msg.header.type_ }, expected);
                conn.send(expected, msg.header.request_id, &ctl::schema::ok_body(data)).unwrap();
            }
        });
        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st = conn.recv(Some(t)).unwrap();
            conn.send(
                ctl::PRE_GET_STATUS,
                st.header.request_id,
                &ctl::schema::ok_body(sample_pre_status_json(true, false, true)),
            )
            .unwrap();
            let m1 = conn.recv(Some(t)).unwrap();
            conn.send(
                ctl::PRE_SET_MUTE,
                m1.header.request_id,
                &ctl::schema::ok_body(json!({"mute": true})),
            )
            .unwrap();
            // Step 4 mute restore fails and pre drops before poll()
            let m2 = conn.recv(Some(t)).unwrap();
            conn.send(
                ctl::PRE_SET_MUTE,
                m2.header.request_id,
                &ctl::schema::error_body(ctl::CODE_NOT_READY, "pre unavailable"),
            )
            .unwrap();
            drop(conn);
            drop(pre_listener);
        });

        {
            let _transition = services.transition();
            rvc_calibrate_locked(&state, &services, &config).unwrap();
        }
        assert!(lock_state(&state)
            .status()
            .degraded
            .iter()
            .any(|d| d.starts_with(RVC_CALIBRATE_MUTE_RESTORE_REASON)));

        // While pre is down/unconverged, poll() must retain RVC_CALIBRATE_MUTE_RESTORE_REASON.
        poll(&state, &services, &config, &presets);
        assert!(lock_state(&state)
            .status()
            .degraded
            .iter()
            .any(|d| d.starts_with(RVC_CALIBRATE_MUTE_RESTORE_REASON)));

        // services stop (finalize_services_stopped) clears it even while pre was unconverged.
        lock_state(&state).finalize_services_stopped();
        assert!(!lock_state(&state)
            .status()
            .degraded
            .iter()
            .any(|d| d.starts_with(RVC_CALIBRATE_MUTE_RESTORE_REASON)));

        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct RecordingFileWorker {
        runs: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        complete: bool,
    }

    impl crate::file::Worker for RecordingFileWorker {
        fn run(&self, ctx: crate::file::JobContext) -> crate::file::Outcome {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.complete {
                let _ = std::fs::write(ctx.storage.result_path(&ctx.job.job_id), b"RIFF0000WAVE");
                crate::file::Outcome::Completed
            } else {
                crate::file::Outcome::Failed("worker should not run while Route::Rvc owns GPU".into())
            }
        }
    }

    fn make_file_coordinator_for_services_test(
        dir: &std::path::Path,
        state: &std::sync::Arc<Mutex<State>>,
        services: &std::sync::Arc<Services>,
        config: Config,
    ) -> (
        Config,
        std::sync::Arc<crate::file::FileCoordinator>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        String,
    ) {
        make_file_coordinator_for_services_test_with_worker(dir, state, services, config, false)
    }

    fn make_file_coordinator_for_services_test_with_worker(
        dir: &std::path::Path,
        state: &std::sync::Arc<Mutex<State>>,
        services: &std::sync::Arc<Services>,
        mut config: Config,
        complete: bool,
    ) -> (
        Config,
        std::sync::Arc<crate::file::FileCoordinator>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        String,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        config.file.storage_dir = dir.join("files");
        let shared = SharedConfig::new(config.clone());
        let presets = Arc::new(PresetManager::new(
            shared.clone(),
            state.clone(),
            services.clone(),
            Arc::new(Mutex::new(
                crate::state_file::StateFile::load(dir.join("state.json")).unwrap(),
            )),
            None,
            Arc::new(Mutex::new(())),
        ));
        let runs = Arc::new(AtomicUsize::new(0));
        let coordinator = Arc::new(
            crate::file::FileCoordinator::new(
                shared,
                state.clone(),
                services.clone(),
                presets,
                Arc::new(AtomicBool::new(true)),
                Arc::new(RecordingFileWorker {
                    runs: runs.clone(),
                    complete,
                }),
            )
            .unwrap(),
        );
        let wav = dir.join("sample.wav");
        std::fs::write(&wav, b"RIFF0000WAVEfmt ").unwrap();
        let submitted = coordinator
            .submit(ctl::schema::FileSubmitRequest {
                path: wav.display().to_string(),
                model_id: Some("demo".to_string()),
            })
            .unwrap();
        let job_id = submitted["job_id"].as_str().unwrap().to_string();
        (config, coordinator, runs, job_id)
    }

    #[test]
    fn reconcile_recovers_route_rvc_after_calibrate_step2_stop_fault_and_keeps_file_job_queued() {
        let (dir, base_config, services, state, presets) =
            make_calibrate_fixture("cal-step2-recover", 200);
        lock_state(&state).commit_route(Route::Rvc);
        let initial_since = lock_state(&state).status().route.since_unix_ms;
        let (config, coordinator, runs, job_id) =
            make_file_coordinator_for_services_test(&dir, &state, &services, base_config);

        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(4).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(4).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            // Conn 1: calibration Step 2 StopStream drops reply after stopping stream.
            let conn1 = rvc_listener.accept().unwrap();
            let h1 = conn1.recv(Some(t)).unwrap();
            conn1.send(ctl::RVC_HELLO, h1.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st1 = conn1.recv(Some(t)).unwrap();
            conn1.send(
                ctl::RVC_GET_STATUS,
                st1.header.request_id,
                &ctl::schema::ok_body(sample_rvc_status_json("streaming", Some("demo"), Some("realtime"))),
            )
            .unwrap();
            let stop = conn1.recv(Some(t)).unwrap();
            assert_eq!({ stop.header.type_ }, ctl::RVC_STOP_STREAM);
            drop(conn1);

            // Conn 2: poll() reconnects -> sees loaded -> StartStream -> must NOT send RVC_STOP_STREAM!
            let conn2 = rvc_listener.accept().unwrap();
            let h2 = conn2.recv(Some(t)).unwrap();
            conn2.send(ctl::RVC_HELLO, h2.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st2 = conn2.recv(Some(t)).unwrap();
            assert_eq!({ st2.header.type_ }, ctl::RVC_GET_STATUS);
            conn2.send(
                ctl::RVC_GET_STATUS,
                st2.header.request_id,
                &ctl::schema::ok_body(sample_rvc_status_json("loaded", Some("demo"), None)),
            )
            .unwrap();
            let load = conn2.recv(Some(t)).unwrap();
            assert_eq!({ load.header.type_ }, ctl::RVC_LOAD_MODEL);
            conn2.send(ctl::RVC_LOAD_MODEL, load.header.request_id, &ctl::schema::ok_body(json!({"model_handle": 1}))).unwrap();
            let start = conn2.recv(Some(t)).unwrap();
            assert_eq!({ start.header.type_ }, ctl::RVC_START_STREAM);
            conn2.send(ctl::RVC_START_STREAM, start.header.request_id, &ctl::schema::ok_body(json!({"stream_kind": "realtime"}))).unwrap();

            // Ensure reconcile does NOT follow StartStream with RVC_STOP_STREAM!
            assert!(
                conn2.recv(Some(Duration::from_millis(120))).is_err(),
                "poll() must not send RVC_STOP_STREAM after recovering Route::Rvc"
            );
        });

        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_GET_STATUS, st1.header.request_id, &ctl::schema::ok_body(sample_pre_status_json(false, false, true))).unwrap();
            let m1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_SET_MUTE, m1.header.request_id, &ctl::schema::ok_body(json!({"mute": true}))).unwrap();
            let m2 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_SET_MUTE, m2.header.request_id, &ctl::schema::ok_body(json!({"mute": false}))).unwrap();

            // poll() pre status & route assert
            let st2 = conn.recv(Some(t)).unwrap();
            let mut pre_json = sample_pre_status_json(false, false, true);
            pre_json["route"] = json!("rvc");
            conn.send(ctl::PRE_GET_STATUS, st2.header.request_id, &ctl::schema::ok_body(pre_json)).unwrap();
        });

        {
            let _transition = services.transition();
            let (code, _) = rvc_calibrate_locked(&state, &services, &config).unwrap_err();
            assert_eq!(code, ctl::CODE_NOT_READY);
        }
        assert!(lock_state(&state).realtime_return_pending());
        assert_eq!(lock_state(&state).gpu_owner(), Some(Activity::Realtime));
        assert_eq!(
            crate::file::arbitrate::next_action(
                lock_state(&state).gpu_owner(),
                false,
                Some(&job_id),
                Route::Rvc,
                Route::Rvc,
                true,
            ),
            crate::file::arbitrate::Action::Idle
        );

        poll(&state, &services, &config, &presets);
        coordinator.tick();

        let status = lock_state(&state).status();
        assert_eq!(status.arbiter.gpu.owner, Some(Activity::Realtime));
        assert!(!lock_state(&state).realtime_return_pending());
        assert_eq!(status.route.since_unix_ms, initial_since);
        assert!(
            !status.degraded.iter().any(|d| d.starts_with(RVC_CALIBRATE_STREAM_RESTORE_REASON) || d.starts_with("rvc realtime return:")),
            "unexpected stale degraded entries: {:?}",
            status.degraded
        );
        assert_eq!(
            crate::file::arbitrate::next_action(
                status.arbiter.gpu.owner,
                false,
                Some(&job_id),
                status.route.desired,
                status.route.active,
                true,
            ),
            crate::file::arbitrate::Action::Idle
        );
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        let job_status = coordinator.status(&job_id).unwrap();
        assert_eq!(job_status["state"], "queued");

        coordinator.shutdown();
        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reconcile_recovers_route_rvc_after_calibrate_step4_start_fail_and_keeps_file_job_queued() {
        let (dir, base_config, services, state, presets) =
            make_calibrate_fixture("cal-step4-recover", 200);
        lock_state(&state).commit_route(Route::Rvc);
        let initial_since = lock_state(&state).status().route.since_unix_ms;
        let (config, coordinator, runs, job_id) =
            make_file_coordinator_for_services_test(&dir, &state, &services, base_config);

        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(4).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(4).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = rvc_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            let st = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("streaming", Some("demo"), Some("realtime")))).unwrap();
            let stop = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_STOP_STREAM, stop.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let cal = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_CALIBRATE, cal.header.request_id, &ctl::schema::ok_body(sample_calibrate_data())).unwrap();
            let load1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_LOAD_MODEL, load1.header.request_id, &ctl::schema::ok_body(json!({"model_handle": 1}))).unwrap();
            let start1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_START_STREAM, start1.header.request_id, &ctl::schema::error_body(ctl::CODE_INFERENCE_FAILED, "transient restart fail")).unwrap();

            // Poll tick 1: still failing StartStream -> rvc_route_ready == false
            let st_p1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_GET_STATUS, st_p1.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("loaded", Some("demo"), None))).unwrap();
            let load2 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_LOAD_MODEL, load2.header.request_id, &ctl::schema::ok_body(json!({"model_handle": 1}))).unwrap();
            let start2 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_START_STREAM, start2.header.request_id, &ctl::schema::error_body(ctl::CODE_INFERENCE_FAILED, "still recovering")).unwrap();

            // Poll tick 2: recovers StartStream -> rvc_route_ready == true, must NOT receive StopStream
            let st_p2 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_GET_STATUS, st_p2.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("loaded", Some("demo"), None))).unwrap();
            let load3 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_LOAD_MODEL, load3.header.request_id, &ctl::schema::ok_body(json!({"model_handle": 1}))).unwrap();
            let start3 = conn.recv(Some(t)).unwrap();
            assert_eq!({ start3.header.type_ }, ctl::RVC_START_STREAM);
            conn.send(ctl::RVC_START_STREAM, start3.header.request_id, &ctl::schema::ok_body(json!({"stream_kind": "realtime"}))).unwrap();
            assert!(
                conn.recv(Some(Duration::from_millis(120))).is_err(),
                "poll() must not send RVC_STOP_STREAM after Step 4 recovery"
            );
        });

        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_pre_status_json(false, false, true))).unwrap();
            let m1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_SET_MUTE, m1.header.request_id, &ctl::schema::ok_body(json!({"mute": true}))).unwrap();
            let m2 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_SET_MUTE, m2.header.request_id, &ctl::schema::ok_body(json!({"mute": false}))).unwrap();
            for _ in 0..2 {
                let pst = conn.recv(Some(t)).unwrap();
                let mut pre_json = sample_pre_status_json(false, false, true);
                pre_json["route"] = json!("rvc");
                conn.send(ctl::PRE_GET_STATUS, pst.header.request_id, &ctl::schema::ok_body(pre_json)).unwrap();
            }
        });

        {
            let _transition = services.transition();
            let data = rvc_calibrate_locked(&state, &services, &config).unwrap();
            assert_eq!(data.pitch_shift, -3);
        }
        assert!(lock_state(&state).realtime_return_pending());
        assert_eq!(lock_state(&state).gpu_owner(), Some(Activity::Realtime));

        // Poll tick 1 (rvc_route_ready == false): must keep ReturningRealtime & Realtime gpu_owner so file job stays Queued!
        poll(&state, &services, &config, &presets);
        coordinator.tick();
        assert!(lock_state(&state).realtime_return_pending());
        assert_eq!(lock_state(&state).gpu_owner(), Some(Activity::Realtime));
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(coordinator.status(&job_id).unwrap()["state"], "queued");

        // Poll tick 2 (rvc_route_ready == true): recovers to Realtime, clears degraded, preserves since_unix_ms, file job stays Queued!
        poll(&state, &services, &config, &presets);
        coordinator.tick();
        let status = lock_state(&state).status();
        assert_eq!(status.arbiter.gpu.owner, Some(Activity::Realtime));
        assert!(!lock_state(&state).realtime_return_pending());
        assert_eq!(status.route.since_unix_ms, initial_since);
        assert!(
            !status.degraded.iter().any(|d| d.starts_with(RVC_CALIBRATE_STREAM_RESTORE_REASON) || d.starts_with("rvc realtime return:")),
            "unexpected stale degraded entries: {:?}",
            status.degraded
        );
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(coordinator.status(&job_id).unwrap()["state"], "queued");

        coordinator.shutdown();
        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn route_set_locked_direct_unblocks_during_returning_realtime_on_route_rvc_and_runs_queued_file_job() {
        let (dir, base_config, services, state, presets) =
            make_calibrate_fixture("cal-direct-unblock", 200);
        lock_state(&state).commit_route(Route::Rvc);
        let (config, coordinator, runs, job_id) =
            make_file_coordinator_for_services_test_with_worker(&dir, &state, &services, base_config, true);

        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(4).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(4).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = rvc_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            // Step 4 StartStream failure during calibration leaves ReturningRealtime on Route::Rvc
            let st = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("streaming", Some("demo"), Some("realtime")))).unwrap();
            let stop1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_STOP_STREAM, stop1.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let cal = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_CALIBRATE, cal.header.request_id, &ctl::schema::ok_body(sample_calibrate_data())).unwrap();
            let load1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_LOAD_MODEL, load1.header.request_id, &ctl::schema::ok_body(json!({"model_handle": 1}))).unwrap();
            let start1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_START_STREAM, start1.header.request_id, &ctl::schema::error_body(ctl::CODE_INFERENCE_FAILED, "transient restart fail")).unwrap();

            // route_set_locked(Route::Direct) calls switch_direct -> return_realtime_lease -> RVC_STOP_STREAM
            let stop2 = conn.recv(Some(t)).unwrap();
            assert_eq!({ stop2.header.type_ }, ctl::RVC_STOP_STREAM);
            conn.send(ctl::RVC_STOP_STREAM, stop2.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            // poll() tick checks RVC_GET_STATUS (loaded, idle) -> must NOT restart realtime stream!
            let st_poll = conn.recv(Some(t)).unwrap();
            assert_eq!({ st_poll.header.type_ }, ctl::RVC_GET_STATUS);
            conn.send(ctl::RVC_GET_STATUS, st_poll.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("loaded", Some("demo"), None))).unwrap();
            assert!(
                conn.recv(Some(Duration::from_millis(120))).is_err(),
                "must not restart realtime stream after switching to Direct"
            );
        });

        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
            let st = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_pre_status_json(false, false, true))).unwrap();
            let m1 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_SET_MUTE, m1.header.request_id, &ctl::schema::ok_body(json!({"mute": true}))).unwrap();
            let m2 = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_SET_MUTE, m2.header.request_id, &ctl::schema::ok_body(json!({"mute": false}))).unwrap();

            // switch_direct switches pre route to direct immediately
            let rt = conn.recv(Some(t)).unwrap();
            assert_eq!({ rt.header.type_ }, ctl::PRE_SET_ROUTE);
            assert_eq!(serde_json::from_slice::<Value>(&rt.body).unwrap()["route"], json!("direct"));
            conn.send(ctl::PRE_SET_ROUTE, rt.header.request_id, &ctl::schema::ok_body(json!({"route": "direct"}))).unwrap();

            // poll() pre status
            let pst = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_GET_STATUS, pst.header.request_id, &ctl::schema::ok_body(sample_pre_status_json(false, false, true))).unwrap();
        });

        {
            let _transition = services.transition();
            let data = rvc_calibrate_locked(&state, &services, &config).unwrap();
            assert_eq!(data.pitch_shift, -3);
        }
        assert!(lock_state(&state).realtime_return_pending());
        assert_eq!(lock_state(&state).route_active(), Route::Rvc);
        assert_eq!(coordinator.status(&job_id).unwrap()["state"], "queued");

        // Switch to Direct while ReturningRealtime is still active on Route::Rvc
        let switched = route_set(&state, &services, &config, &presets, Route::Direct).unwrap();
        assert_eq!(switched, Route::Direct);
        let mid = lock_state(&state).status();
        assert_eq!(mid.route.active, Route::Direct);
        assert_eq!(mid.route.desired, Route::Direct);
        assert_eq!(mid.arbiter.gpu.owner, None);
        assert!(!lock_state(&state).realtime_return_pending());
        assert!(
            !mid.degraded.iter().any(|d| d.starts_with(RVC_CALIBRATE_STREAM_RESTORE_REASON) || d.starts_with("rvc realtime return:")),
            "unexpected stale degraded entries: {:?}",
            mid.degraded
        );

        // poll() + coordinator.tick() starts the queued file job and completes it
        poll(&state, &services, &config, &presets);
        coordinator.tick();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if coordinator.status(&job_id).unwrap()["state"] == "completed" {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            coordinator.tick();
        }
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(coordinator.status(&job_id).unwrap()["state"], "completed");

        coordinator.shutdown();
        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reconcile_switches_direct_when_desired_direct_and_returning_realtime_on_route_rvc() {
        let (dir, config, services, state, presets) =
            make_calibrate_fixture("cal-reconcile-direct", 200);
        {
            let mut s = lock_state(&state);
            s.commit_route(Route::Rvc);
            s.set_route_desired(Route::Direct);
            s.record_realtime_return(Some("timeout".into()));
            s.push_degraded(format!("{RVC_CALIBRATE_STREAM_RESTORE_REASON} timeout"));
        }

        let rvc_listener = Seqpacket::bind(&config.rvc_socket()).unwrap();
        rvc_listener.listen(2).unwrap();
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(2).unwrap();

        let rvc_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = rvc_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::RVC_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            // poll_rvc
            let st = conn.recv(Some(t)).unwrap();
            assert_eq!({ st.header.type_ }, ctl::RVC_GET_STATUS);
            conn.send(ctl::RVC_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(sample_rvc_status_json("loaded", Some("demo"), None))).unwrap();

            // reconcile sees desired == Direct && returning_realtime on Route::Rvc -> calls switch_direct -> RVC_STOP_STREAM only
            let stop = conn.recv(Some(t)).unwrap();
            assert_eq!({ stop.header.type_ }, ctl::RVC_STOP_STREAM);
            conn.send(ctl::RVC_STOP_STREAM, stop.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            assert!(
                conn.recv(Some(Duration::from_millis(120))).is_err(),
                "reconcile must not call LoadModel/StartStream when desired == Direct"
            );
        });

        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            let st = conn.recv(Some(t)).unwrap();
            assert_eq!({ st.header.type_ }, ctl::PRE_GET_STATUS);
            let mut pre_json = sample_pre_status_json(false, false, true);
            pre_json["route"] = json!("rvc");
            conn.send(ctl::PRE_GET_STATUS, st.header.request_id, &ctl::schema::ok_body(pre_json)).unwrap();

            let fm = conn.recv(Some(t)).unwrap();
            assert_eq!({ fm.header.type_ }, ctl::PRE_SET_FILE_MODE);
            conn.send(ctl::PRE_SET_FILE_MODE, fm.header.request_id, &ctl::schema::ok_body(json!({"active": false}))).unwrap();

            let rt = conn.recv(Some(t)).unwrap();
            assert_eq!({ rt.header.type_ }, ctl::PRE_SET_ROUTE);
            assert_eq!(serde_json::from_slice::<Value>(&rt.body).unwrap()["route"], json!("direct"));
            conn.send(ctl::PRE_SET_ROUTE, rt.header.request_id, &ctl::schema::ok_body(json!({"route": "direct"}))).unwrap();
        });

        poll(&state, &services, &config, &presets);

        let status = lock_state(&state).status();
        assert_eq!(status.route.active, Route::Direct);
        assert_eq!(status.route.desired, Route::Direct);
        assert_eq!(status.arbiter.gpu.owner, None);
        assert!(!lock_state(&state).realtime_return_pending());
        assert!(
            !status.degraded.iter().any(|d| d.starts_with(RVC_CALIBRATE_STREAM_RESTORE_REASON) || d.starts_with("rvc realtime return:")),
            "unexpected stale degraded entries: {:?}",
            status.degraded
        );

        rvc_peer.join().unwrap();
        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reconcile_devices_switches_fallback_and_restores_over_pre_rpc() {
        let dir = crate::file::testutil::temp_dir("reconcile-devices");
        let mut config = Config::default();
        config.daemon.run_dir = dir.clone();
        config.pre.capture_device = "plughw:CARD=MIC,DEV=0".to_string();
        config.pre.playback_device = "plughw:CARD=Device,DEV=0".to_string();
        let shared = SharedConfig::new(config.clone());
        let services = Services::new(&shared);
        let pre_listener = Seqpacket::bind(&config.pre_socket()).unwrap();
        pre_listener.listen(4).unwrap();

        let pre_peer = std::thread::spawn(move || {
            let t = Duration::from_secs(2);
            let conn = pre_listener.accept().unwrap();
            let h = conn.recv(Some(t)).unwrap();
            conn.send(ctl::PRE_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();

            // 第 1 次切换：降级到 plughw:CARD=Device,DEV=0
            let req1 = conn.recv(Some(t)).unwrap();
            assert_eq!({ req1.header.type_ }, ctl::PRE_SET_DEVICE);
            let body1: DeviceUseRequest = serde_json::from_slice(&req1.body).unwrap();
            assert_eq!(body1.kind, DeviceKind::Capture);
            assert_eq!(body1.device, "plughw:CARD=Device,DEV=0");
            conn.send(
                ctl::PRE_SET_DEVICE,
                req1.header.request_id,
                &ctl::schema::ok_body(json!({"kind":"capture","device":body1.device,"previous_device":"plughw:CARD=MIC,DEV=0"})),
            )
            .unwrap();

            // 第 2 次切换：主麦插回，切回 plughw:CARD=MIC,DEV=0
            let req2 = conn.recv(Some(t)).unwrap();
            assert_eq!({ req2.header.type_ }, ctl::PRE_SET_DEVICE);
            let body2: DeviceUseRequest = serde_json::from_slice(&req2.body).unwrap();
            assert_eq!(body2.kind, DeviceKind::Capture);
            assert_eq!(body2.device, "plughw:CARD=MIC,DEV=0");
            conn.send(
                ctl::PRE_SET_DEVICE,
                req2.header.request_id,
                &ctl::schema::ok_body(json!({"kind":"capture","device":body2.device,"previous_device":"plughw:CARD=Device,DEV=0"})),
            )
            .unwrap();
        });

        let t0 = Instant::now();
        let only_dongle = vec![UsbAudioDevice {
            id: "plughw:CARD=Device,DEV=0".to_string(),
            has_capture: true,
            has_playback: true,
        }];
        let mut pre: PreStatus = serde_json::from_value(json!({
            "state": "running",
            "route": "direct",
            "mute": false,
            "capture_device": "plughw:CARD=MIC,DEV=0",
            "playback_device": "plughw:CARD=Device,DEV=0",
            "capture_active": false,
            "playback_active": true,
            "frames_captured": 0,
            "frames_played": 10,
            "frames_dropped": 0,
            "queue_depth": 0,
            "consumer_drops": {},
            "last_error": "capture open (plughw:CARD=MIC,DEV=0): ENODEV",
            "version": "0.1.0"
        }))
        .unwrap();

        // t=0 建立基线，报待机不切换。
        let mut degraded = Vec::new();
        reconcile_devices_with(&services, &config, &mut pre, &only_dongle, t0, &mut degraded);
        assert_eq!(degraded, vec!["pre capture standby: plughw:CARD=MIC,DEV=0"]);

        // t=5s 自动降级切换到 Device，并同步更新共享配置与降级提示。
        degraded.clear();
        reconcile_devices_with(
            &services,
            &config,
            &mut pre,
            &only_dongle,
            t0 + Duration::from_secs(5),
            &mut degraded,
        );
        assert_eq!(pre.capture_device, "plughw:CARD=Device,DEV=0");
        assert!(pre.capture_active);
        assert_eq!(shared.snapshot().pre.capture_device, "plughw:CARD=Device,DEV=0");
        assert_eq!(
            degraded,
            vec!["pre capture fallback: plughw:CARD=Device,DEV=0 (preferred plughw:CARD=MIC,DEV=0)"]
        );

        // t=7s 主麦 MIC 插回，自动切回并清除降级。
        let both = vec![
            UsbAudioDevice {
                id: "plughw:CARD=Device,DEV=0".to_string(),
                has_capture: true,
                has_playback: true,
            },
            UsbAudioDevice {
                id: "plughw:CARD=MIC,DEV=0".to_string(),
                has_capture: true,
                has_playback: false,
            },
        ];
        degraded.clear();
        reconcile_devices_with(
            &services,
            &config,
            &mut pre,
            &both,
            t0 + Duration::from_secs(7),
            &mut degraded,
        );
        assert_eq!(pre.capture_device, "plughw:CARD=MIC,DEV=0");
        assert_eq!(shared.snapshot().pre.capture_device, "plughw:CARD=MIC,DEV=0");
        assert!(degraded.is_empty(), "{degraded:?}");

        pre_peer.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reconcile_unloads_unexpected_tts_in_applied_direct_and_rvc_modes() {
        for mode in [OutputMode::Direct, OutputMode::Rvc] {
            let (dir, config, services, state, presets) =
                make_calibrate_fixture("reconcile-unload-tts", 300);
            {
                let mut st = lock_state(&state);
                st.output_mode = Some(ctl::schema::OutputModeStatus {
                    requested: mode,
                    applied: Some(mode),
                    phase: OutputPhase::Applied,
                    last_error: None,
                });
                if mode == OutputMode::Rvc {
                    st.commit_route(Route::Rvc);
                }
            }
            let tts_listener = Seqpacket::bind(&config.tts_socket()).unwrap();
            tts_listener.listen(2).unwrap();
            let tts_peer = std::thread::spawn(move || {
                let t = Duration::from_secs(2);
                let conn = tts_listener.accept().unwrap();
                let h = conn.recv(Some(t)).unwrap();
                assert_eq!({ h.header.type_ }, ctl::TTS_HELLO);
                conn.send(ctl::TTS_HELLO, h.header.request_id, &ctl::schema::ok_body(json!({}))).unwrap();
                let unload = conn.recv(Some(t)).unwrap();
                assert_eq!({ unload.header.type_ }, ctl::TTS_UNLOAD_MODEL);
                conn.send(
                    ctl::TTS_UNLOAD_MODEL,
                    unload.header.request_id,
                    &ctl::schema::ok_body(json!({"model_loaded": false})),
                )
                .unwrap();
            });

            let mut tts_status = TtsStatus {
                model_loaded: true,
                state: "idle".to_string(),
                version: "0.1.0".to_string(),
                ..Default::default()
            };
            lock_state(&state).set_tts_status(Some(tts_status.clone()));
            let _transition = services.transition();
            let mut degraded = Vec::new();
            reconcile(
                &state,
                &services,
                &config,
                &presets,
                None,
                None,
                Some(&mut tts_status),
                &mut degraded,
            );
            assert!(degraded.is_empty(), "{degraded:?}");
            assert!(!tts_status.model_loaded);
            assert!(!lock_state(&state).tts_model_loaded());

            tts_peer.join().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn reconcile_clears_calibrate_tts_restore_degraded_when_broadcast_tts_loaded() {
        let (dir, config, services, state, presets) =
            make_calibrate_fixture("reconcile-clear-tts-restore", 300);
        {
            let mut st = lock_state(&state);
            st.output_mode = Some(ctl::schema::OutputModeStatus {
                requested: OutputMode::Broadcast,
                applied: Some(OutputMode::Broadcast),
                phase: OutputPhase::Applied,
                last_error: None,
            });
            st.push_degraded(format!("{RVC_CALIBRATE_TTS_RESTORE_REASON} NotReady: busy"));
        }
        let mut tts_status = TtsStatus {
            model_loaded: true,
            state: "idle".to_string(),
            version: "0.1.0".to_string(),
            ..Default::default()
        };
        let _transition = services.transition();
        let mut degraded = Vec::new();
        reconcile(
            &state,
            &services,
            &config,
            &presets,
            None,
            None,
            Some(&mut tts_status),
            &mut degraded,
        );
        assert!(degraded.is_empty(), "{degraded:?}");
        assert!(
            !lock_state(&state)
                .status()
                .degraded
                .iter()
                .any(|d| d.starts_with(RVC_CALIBRATE_TTS_RESTORE_REASON)),
            "Broadcast TTS loaded must clear stale restore degraded prefix"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
