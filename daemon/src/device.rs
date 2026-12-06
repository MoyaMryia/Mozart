//! 音频设备枚举（SPEC-04）：ALSA `snd_device_name_hint` 按需查询，不缓存
//! （USB 插拔）。pre 只打开配置的设备，不做枚举。
//!
//! 默认清单在 `default` 与 `plughw:` 之上隐藏未接入的设备：
//! `tegra-ape` 只保留 mixer 路由接通的 ADMAIF 通道，jack 为 off 的设备隐藏。
//! 标签取 ALSA 描述首行，不带别名类型后缀。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::ErrorKind;
use std::sync::Once;
use std::time::{Duration, Instant};

use alsa::ctl::ElemIface;
use alsa::device_name::HintIter;
use alsa::hctl::HCtl;
use alsa::mixer::{Mixer, Selem, SelemChannelId};
use alsa::Direction;
use mozart_core::ctl;
use mozart_core::ctl::schema::{self, DeviceEntry, DeviceKind, PreStatus};
use serde_json::json;

/// 板内音频总线的 ALSA 驱动名：APE 的 ADMAIF 通道按 mixer 路由判断是否接入。
const INTERNAL_DRIVERS: &[&str] = &["tegra-ape"];
/// Linux `snd-usb-audio` 在 `/proc/asound/cards` 中的驱动标识。
const USB_AUDIO_DRIVER: &str = "USB-Audio";
/// 待机超过该时长且原设备未回连时，daemon 自动降级切换到其他在线 USB 声卡。
const AUTO_FALLBACK_WAIT: Duration = Duration::from_secs(5);
/// 自动切换某目标设备失败后的冷却期，避免每轮轮询反复死磕不可用设备。
const AUTO_SWITCH_COOLDOWN: Duration = Duration::from_secs(10);
/// 新插 USB 设备首次打开失败（常见于 udev 权限初始化竞态）后的单次重试延迟。
const HOTPLUG_RETRY_DELAY: Duration = Duration::from_secs(2);
/// APE 的 ADMAIF 通道数：PCM 设备号 = ADMAIF 编号 - 1。
const ADMAIF_CHANNELS: u32 = 20;
const CARDS_PATH: &str = "/proc/asound/cards";

/// 探测失败按 fail-open 保留设备，只在日志里留一次原因，避免每次请求刷屏。
static CARDS_READ_WARNED: Once = Once::new();
static JACK_READ_WARNED: Once = Once::new();
static ROUTED_READ_WARNED: Once = Once::new();

/// 枚举采集/播放设备：id 为 ALSA 名（配置用），label 为人读标签。
/// IOID 缺省的双向设备各出一条 capture 与 playback。
/// 枚举失败带原因返回；无声卡主机通常得到空清单。
pub fn list() -> Result<Vec<DeviceEntry>, (String, String)> {
    let hints = HintIter::new_str(None, "pcm").map_err(|err| {
        (
            ctl::CODE_INTERNAL.to_string(),
            format!("snd_device_name_hint: {err}"),
        )
    })?;
    let mut devices = Vec::new();
    for hint in hints {
        let Some(id) = hint.name else { continue };
        // DESC 首行是「卡名, 设备名」，其余行说明别名类型；只留首行。
        let label = hint
            .desc
            .map(|desc| human_label(&desc))
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| id.clone());
        match hint.direction {
            Some(Direction::Capture) => devices.push(entry(&id, &label, "capture")),
            Some(Direction::Playback) => devices.push(entry(&id, &label, "playback")),
            None => {
                devices.push(entry(&id, &label, "capture"));
                devices.push(entry(&id, &label, "playback"));
            }
        }
    }
    Ok(devices)
}

fn entry(id: &str, label: &str, kind: &str) -> DeviceEntry {
    DeviceEntry {
        id: id.to_string(),
        label: label.to_string(),
        kind: kind.to_string(),
    }
}

/// 只留 ALSA 描述首行并压成单行：通用别名后缀会把网页下拉撑长截断。
fn human_label(desc: &str) -> String {
    desc.lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 默认清单只保留配置首选：plughw（带软件转换的硬件）与 default。
/// 其余 ALSA 别名（hw/dmix/dsnoop/surround 等）经 `device list --all` 查看。
fn is_default_visible(id: &str) -> bool {
    id == "default" || id.starts_with("plughw:")
}

/// 默认清单的硬件可见性：隐藏板内未接通的 ADMAIF 与 jack 为 off 的设备。
/// 读不到声卡信息时放行，枚举失败不应清空清单。
struct DefaultVisibility {
    drivers: HashMap<String, String>,
    jacks: HashMap<String, HashMap<u32, bool>>,
    routed: HashMap<String, Routed>,
}

/// APE 每个 ADMAIF 通道的采集/播放路由；两条路径方向独立。
#[derive(Default)]
struct Routed {
    capture: HashSet<u32>,
    playback: HashSet<u32>,
}

impl DefaultVisibility {
    fn detect() -> Self {
        let drivers = match std::fs::read_to_string(CARDS_PATH) {
            Ok(text) => parse_card_drivers(&text),
            // 无声卡主机（如开发机）没有该文件，属于正常情况。
            Err(err) if err.kind() == ErrorKind::NotFound => HashMap::new(),
            Err(err) => {
                CARDS_READ_WARNED.call_once(|| {
                    eprintln!(
                        "mozart-daemon: device visibility: read {CARDS_PATH}: {err}; listing all devices"
                    );
                });
                HashMap::new()
            }
        };
        let mut jacks = HashMap::new();
        let mut routed = HashMap::new();
        for (card, driver) in &drivers {
            if let Some(map) = read_jacks(card) {
                if !map.is_empty() {
                    jacks.insert(card.clone(), map);
                }
            }
            if INTERNAL_DRIVERS.contains(&driver.as_str()) {
                match read_routed(card) {
                    Some(devices) => {
                        routed.insert(card.clone(), devices);
                    }
                    None => ROUTED_READ_WARNED.call_once(|| {
                        eprintln!(
                            "mozart-daemon: device visibility: read mixer routes of {card}: unavailable; keeping its devices"
                        );
                    }),
                }
            }
        }
        Self {
            drivers,
            jacks,
            routed,
        }
    }

    fn visible(&self, device: &DeviceEntry) -> bool {
        if !is_default_visible(&device.id) {
            return false;
        }
        let Some((card, dev)) = parse_card_alias(&device.id) else {
            return true;
        };
        if self
            .drivers
            .get(card)
            .is_some_and(|driver| INTERNAL_DRIVERS.contains(&driver.as_str()))
        {
            let Some(routed) = self.routed.get(card) else {
                return true;
            };
            let Some(dev) = dev else { return true };
            // 板内总线只保留路由接通的通道，采集与播放分别判断。
            return match device.kind.as_str() {
                "capture" => routed.capture.contains(&dev),
                "playback" => routed.playback.contains(&dev),
                _ => true,
            };
        }
        // 有 jack 控件且为 off 说明物理口未连接；没有 jack 控件的声卡照常保留。
        match dev.and_then(|dev| self.jacks.get(card).and_then(|jacks| jacks.get(&dev))) {
            Some(false) => false,
            _ => true,
        }
    }
}

/// 解析 `/proc/asound/cards` 的 ` 1 [HDA ]: tegra-hda - ...` 行为卡名 → 驱动名。
/// 续行是长名文本，可能含方括号；用行首卡号是否为数字排除。
fn parse_card_drivers(text: &str) -> HashMap<String, String> {
    let mut drivers = HashMap::new();
    for line in text.lines() {
        let Some(open) = line.find('[') else { continue };
        let index = line[..open].trim();
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Some(close) = line[open..].find(']').map(|i| open + i) else {
            continue;
        };
        let id = line[open + 1..close].trim();
        let Some(rest) = line[close + 1..].trim_start().strip_prefix(": ") else {
            continue;
        };
        let Some(driver) = rest.split_whitespace().next() else {
            continue;
        };
        if !id.is_empty() {
            drivers.insert(id.to_string(), driver.to_string());
        }
    }
    drivers
}

/// 从 `plughw:CARD=<id>,DEV=<n>[,SUBDEV=<n>]` 取出卡名与 PCM 设备号。
/// 非 CARD= 形式返回 None，调用方按放行处理。
fn parse_card_alias(id: &str) -> Option<(&str, Option<u32>)> {
    let mut card = None;
    let mut dev = None;
    for field in id.split_once(':')?.1.split(',') {
        if let Some(value) = field.strip_prefix("CARD=") {
            card = Some(value);
        } else if let Some(value) = field.strip_prefix("DEV=") {
            dev = value.parse().ok();
        }
    }
    Some((card?, dev))
}

/// 读声卡控制面的 jack 开关（如 `HDMI/DP,pcm=3 Jack`）：PCM 设备号 → 是否连接。
/// 打不开控制面或读控件失败时返回 None，调用方按可见保留。
fn read_jacks(card: &str) -> Option<HashMap<u32, bool>> {
    let hctl = HCtl::new(&format!("hw:CARD={card}"), false)
        .and_then(|hctl| hctl.load().map(|()| hctl));
    let hctl = match hctl {
        Ok(hctl) => hctl,
        Err(err) => {
            JACK_READ_WARNED.call_once(|| {
                eprintln!(
                    "mozart-daemon: device visibility: open jack controls of {card}: {err}; keeping its devices"
                );
            });
            return None;
        }
    };
    let mut jacks = HashMap::new();
    let mut failed = false;
    for elem in hctl.elem_iter() {
        let Ok(id) = elem.get_id() else {
            failed = true;
            continue;
        };
        if id.get_interface() != ElemIface::Card {
            continue;
        }
        let Ok(name) = id.get_name() else {
            failed = true;
            continue;
        };
        let Some(dev) = jack_pcm(name) else { continue };
        let Ok(value) = elem.read() else {
            failed = true;
            continue;
        };
        let Some(connected) = value.get_boolean(0) else {
            failed = true;
            continue;
        };
        *jacks.entry(dev).or_insert(false) |= connected;
    }
    if failed {
        JACK_READ_WARNED.call_once(|| {
            eprintln!(
                "mozart-daemon: device visibility: read jack controls of {card}: some controls unreadable; deciding from readable controls"
            );
        });
    }
    Some(jacks)
}

fn jack_pcm(name: &str) -> Option<u32> {
    if !name.ends_with(" Jack") {
        return None;
    }
    let rest = name.split_once("pcm=")?.1;
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// 读 APE mixer 路由，返回采集与播放各自接通的 PCM 设备号（ADMAIF 编号 - 1）。
/// 打不开 mixer、没有 mux 控件或任一 mux 控件读取失败时返回 None，调用方按可见保留。
fn read_routed(card: &str) -> Option<Routed> {
    let mixer = Mixer::new(&format!("hw:CARD={card}"), false).ok()?;
    let mut controls = Vec::new();
    for elem in mixer.iter() {
        let Some(selem) = Selem::new(elem) else { continue };
        let id = selem.get_id();
        let name = id.get_name().ok()?;
        let Some((kind, num)) = mux_control(name) else {
            continue;
        };
        if !selem.is_enumerated() {
            return None;
        }
        let current = selem.get_enum_item(SelemChannelId::mono()).ok()?;
        let value = selem.get_enum_item_name(current).ok()?;
        controls.push((kind, num, value));
    }
    routed_devices(&controls)
}

/// 路由判据：`ADMAIFn Mux` 选了非 None 源（采集），
/// 或 I2S/DSPK 的 Mux 选中 `ADMAIFn`（播放），分别记入对应方向。
fn routed_devices(controls: &[(MuxKind, u32, String)]) -> Option<Routed> {
    if controls.is_empty() {
        return None;
    }
    let dev_of = |num: u32| num.checked_sub(1).filter(|dev| *dev < ADMAIF_CHANNELS);
    let mut routed = Routed::default();
    for (kind, num, value) in controls {
        match kind {
            MuxKind::Admaif => {
                if value != "None" {
                    if let Some(dev) = dev_of(*num) {
                        routed.capture.insert(dev);
                    }
                }
            }
            MuxKind::I2s | MuxKind::Dspk => {
                if let Some(source) = admaif_number(value) {
                    if let Some(dev) = dev_of(source) {
                        routed.playback.insert(dev);
                    }
                }
            }
        }
    }
    Some(routed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MuxKind {
    Admaif,
    I2s,
    Dspk,
}

/// `ADMAIF3 Mux` → (Admaif, 3)；`I2S2 Mux` → (I2s, 2)。
fn mux_control(name: &str) -> Option<(MuxKind, u32)> {
    let base = name.strip_suffix(" Mux")?;
    for (kind, prefix) in [
        (MuxKind::Admaif, "ADMAIF"),
        (MuxKind::I2s, "I2S"),
        (MuxKind::Dspk, "DSPK"),
    ] {
        let Some(digits) = base.strip_prefix(prefix) else {
            continue;
        };
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Some((kind, digits.parse().ok()?));
        }
    }
    None
}

fn admaif_number(name: &str) -> Option<u32> {
    name.strip_prefix("ADMAIF")?.parse().ok()
}

/// 枚举并按 all 筛选，组装 DAEMON_DEVICE_LIST 应答。
/// enumerate 注入真实 ALSA 枚举或测试夹具；筛选规则见 DefaultVisibility。
pub fn list_reply(
    all: bool,
    enumerate: impl Fn() -> Result<Vec<DeviceEntry>, (String, String)>,
) -> (Vec<u8>, bool) {
    let visibility = if all {
        None
    } else {
        Some(DefaultVisibility::detect())
    };
    reply_with(enumerate, visibility.as_ref())
}

/// visibility 为 None 时返回完整清单；测试用夹具替代真实声卡探测。
fn reply_with(
    enumerate: impl Fn() -> Result<Vec<DeviceEntry>, (String, String)>,
    visibility: Option<&DefaultVisibility>,
) -> (Vec<u8>, bool) {
    match enumerate() {
        Ok(devices) => {
            let devices = match visibility {
                Some(visibility) => filter_default(devices, visibility),
                None => devices,
            };
            (schema::ok_body(json!({"devices": devices})), false)
        }
        Err((code, reason)) => (schema::error_body(&code, &reason), false),
    }
}

fn filter_default(devices: Vec<DeviceEntry>, visibility: &DefaultVisibility) -> Vec<DeviceEntry> {
    devices
        .into_iter()
        .filter(|device| visibility.visible(device))
        .collect()
}

/// 设备存在性校验（SPEC-04 配置/切换设备时对照当前清单）：id 归一化去掉
/// SUBDEV 后缀后按方向匹配枚举清单。枚举失败带原因返回。
pub fn exists(id: &str, kind: &str) -> Result<bool, (String, String)> {
    let normalized = strip_subdevice(id);
    let devices = list()?;
    Ok(devices.iter().any(|d| d.id == normalized && d.kind == kind))
}

/// 去掉 ALSA 名尾部的 ",SUBDEV=<数字>"：枚举清单按设备（无子设备号），
/// 配置可带子设备号（如 snd-aloop 指定 SUBDEV）。非数字后缀不剥离。
fn strip_subdevice(id: &str) -> &str {
    const SUFFIX: &str = ",SUBDEV=";
    match id.rfind(SUFFIX) {
        Some(pos) => {
            let tail = &id[pos + SUFFIX.len()..];
            if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                &id[..pos]
            } else {
                id
            }
        }
        None => id,
    }
}

/// 在线实际可用的 USB 声卡（`plughw:CARD=...,DEV=...`），按 `id` 汇总采集与播放能力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbAudioDevice {
    pub id: String,
    pub has_capture: bool,
    pub has_playback: bool,
}

impl UsbAudioDevice {
    fn supports(&self, kind: DeviceKind) -> bool {
        match kind {
            DeviceKind::Capture => self.has_capture,
            DeviceKind::Playback => self.has_playback,
        }
    }

    fn is_dedicated_mic(&self) -> bool {
        self.has_capture && !self.has_playback
    }
}

/// 枚举当前实际在线的 USB 音频设备（仅 `plughw:` 且驱动为 `USB-Audio`、未被 jack 标 off）。
/// 先查 `/proc/asound/cards`：无 USB 声卡时直接返回空清单，避免每轮轮询触发 ALSA 全量探测。
pub fn list_usb_audio() -> Result<Vec<UsbAudioDevice>, (String, String)> {
    let drivers = match std::fs::read_to_string(CARDS_PATH) {
        Ok(text) => parse_card_drivers(&text),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err((
                ctl::CODE_INTERNAL.to_string(),
                format!("read {CARDS_PATH}: {err}"),
            ));
        }
    };
    if !drivers.values().any(|driver| driver == USB_AUDIO_DRIVER) {
        return Ok(Vec::new());
    }
    let mut jacks = HashMap::new();
    for (card, driver) in &drivers {
        if driver == USB_AUDIO_DRIVER {
            if let Some(map) = read_jacks(card) {
                if !map.is_empty() {
                    jacks.insert(card.clone(), map);
                }
            }
        }
    }
    let devices = list()?;
    Ok(collect_usb_audio(&devices, &drivers, &jacks))
}

fn collect_usb_audio(
    devices: &[DeviceEntry],
    drivers: &HashMap<String, String>,
    jacks: &HashMap<String, HashMap<u32, bool>>,
) -> Vec<UsbAudioDevice> {
    let mut merged: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for device in devices {
        if !device.id.starts_with("plughw:") {
            continue;
        }
        let Some((card, dev)) = parse_card_alias(&device.id) else {
            continue;
        };
        if drivers.get(card).map(String::as_str) != Some(USB_AUDIO_DRIVER) {
            continue;
        }
        if matches!(
            dev.and_then(|d| jacks.get(card).and_then(|m| m.get(&d))),
            Some(false)
        ) {
            continue;
        }
        let entry = merged.entry(device.id.clone()).or_insert((false, false));
        match device.kind.as_str() {
            "capture" => entry.0 = true,
            "playback" => entry.1 = true,
            _ => {}
        }
    }
    merged
        .into_iter()
        .map(|(id, (has_capture, has_playback))| UsbAudioDevice {
            id,
            has_capture,
            has_playback,
        })
        .collect()
}

/// 去掉 ALSA 卡名尾部 `_<纯数字>` 重插编号后缀（如 `MIC_1` → `MIC`）。
fn card_family_base(card: &str) -> &str {
    match card.rsplit_once('_') {
        Some((base, suffix))
            if !base.is_empty()
                && !suffix.is_empty()
                && suffix.bytes().all(|b| b.is_ascii_digit()) =>
        {
            base
        }
        _ => card,
    }
}

/// 判断两个设备是否属于同一 USB 声卡家族（同 PCM 设备号，卡名去 `_<数字>` 后主干一致）。
/// `candidate` 来自 `UsbAudioDevice.id`，不含 `,SUBDEV=`。
fn is_same_card_family(preferred: &str, candidate: &str) -> bool {
    let Some((pref_card, pref_dev)) = parse_card_alias(strip_subdevice(preferred)) else {
        return false;
    };
    let Some((cand_card, cand_dev)) = parse_card_alias(candidate) else {
        return false;
    };
    pref_dev == cand_dev && card_family_base(pref_card) == card_family_base(cand_card)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchMode {
    /// 切回原期望主设备，清除降级标记。
    RestorePreferred,
    /// 采纳新插入的真实 USB 设备为新的期望主设备（非降级）。
    AdoptNew,
    /// 原主设备缺席，临时降级切至备用 USB 设备（保留原期望主设备以便插回自动切回）。
    Fallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSwitch {
    pub kind: DeviceKind,
    pub target: String,
    pub mode: SwitchMode,
}

struct ChannelTracker {
    preferred: String,
    degraded_to: Option<String>,
    standby_since: Option<Instant>,
    /// 冷却表：键统一经 `strip_subdevice` 归一化。
    cooldowns: HashMap<String, Instant>,
    /// 新插设备首次打开失败后的单次短延迟重试（覆盖 udev 节点初始化竞态，不无限重撞）。
    hotplug_retry: Option<(PlannedSwitch, Instant)>,
    /// 最近一次自动切换失败的可查询原因（避免冷却期或热插失败后在 `degraded` 中瞬间消失）。
    last_switch_error: Option<String>,
}

impl ChannelTracker {
    fn new(preferred: String) -> Self {
        Self {
            preferred,
            degraded_to: None,
            standby_since: None,
            cooldowns: HashMap::new(),
            hotplug_retry: None,
            last_switch_error: None,
        }
    }

    fn reset(&mut self, preferred: String) {
        self.preferred = preferred;
        self.degraded_to = None;
        self.standby_since = None;
        self.cooldowns.clear();
        self.hotplug_retry = None;
        self.last_switch_error = None;
    }

    fn on_manual_switch(&mut self, device: String) {
        self.preferred = device.clone();
        self.degraded_to = None;
        self.standby_since = None;
        self.cooldowns.remove(strip_subdevice(&device));
        self.hotplug_retry = None;
        self.last_switch_error = None;
    }

    fn is_cooling(&self, id: &str) -> bool {
        self.cooldowns.contains_key(strip_subdevice(id))
    }

    fn preferred_matches(&self, candidate_id: &str) -> bool {
        strip_subdevice(&self.preferred) == candidate_id
    }

    fn is_current_backup(&self, candidate_id: &str) -> bool {
        self.degraded_to.as_deref() == Some(candidate_id)
    }

    fn plan(
        &mut self,
        kind: DeviceKind,
        current: &str,
        active: bool,
        usb_devices: &[UsbAudioDevice],
        newly_plugged: &[&UsbAudioDevice],
        now: Instant,
    ) -> Option<PlannedSwitch> {
        self.cooldowns.retain(|_, until| *until > now);
        let current_norm = strip_subdevice(current);
        if active {
            self.standby_since = None;
            if self.preferred_matches(current_norm) {
                self.degraded_to = None;
                self.last_switch_error = None;
            }
        } else {
            self.standby_since.get_or_insert(now);
        }

        // 1. 运行中新插入的真实 USB 设备（调用方已按方向过滤）：
        // 若当前侧待机，同名重插也立刻触发热切，免等 pre 的 5 s 退避。
        let fresh: Vec<&UsbAudioDevice> = newly_plugged
            .iter()
            .copied()
            .filter(|d| (!active || d.id != current_norm) && !self.is_cooling(&d.id))
            .collect();
        if !fresh.is_empty() {
            if fresh.iter().any(|d| self.preferred_matches(&d.id)) {
                self.hotplug_retry = None;
                return Some(PlannedSwitch {
                    kind,
                    target: self.preferred.clone(),
                    mode: SwitchMode::RestorePreferred,
                });
            }
            if let Some(dev) = fresh
                .iter()
                .copied()
                .find(|d| is_same_card_family(&self.preferred, &d.id))
            {
                let mode = if self.degraded_to.is_some() || !active {
                    SwitchMode::Fallback
                } else {
                    SwitchMode::AdoptNew
                };
                self.hotplug_retry = None;
                return Some(PlannedSwitch {
                    kind,
                    target: dev.id.clone(),
                    mode,
                });
            }
            match kind {
                DeviceKind::Playback => {
                    let dev = fresh[0];
                    let mode = if self.is_current_backup(&dev.id) {
                        SwitchMode::Fallback
                    } else {
                        SwitchMode::AdoptNew
                    };
                    self.hotplug_retry = None;
                    return Some(PlannedSwitch {
                        kind,
                        target: dev.id.clone(),
                        mode,
                    });
                }
                DeviceKind::Capture => {
                    if let Some(mic) = fresh.iter().copied().find(|d| d.is_dedicated_mic()) {
                        let mode = if self.is_current_backup(&mic.id) {
                            SwitchMode::Fallback
                        } else {
                            SwitchMode::AdoptNew
                        };
                        self.hotplug_retry = None;
                        return Some(PlannedSwitch {
                            kind,
                            target: mic.id.clone(),
                            mode,
                        });
                    }
                    // 新插的是二合一 USB 声卡（带输出）：仅在当前待机或已降级时接管输入，不抢占正常独立麦。
                    if !active || self.degraded_to.is_some() {
                        self.hotplug_retry = None;
                        return Some(PlannedSwitch {
                            kind,
                            target: fresh[0].id.clone(),
                            mode: SwitchMode::Fallback,
                        });
                    }
                }
            }
        }

        // 2. 新插设备首次打开失败后的单次短延迟重试（仅当目标仍在线且未切过去）。
        if let Some((pending, due)) = &self.hotplug_retry {
            let target_norm = strip_subdevice(&pending.target);
            let still_present = usb_devices
                .iter()
                .any(|d| d.supports(kind) && d.id == target_norm);
            if !still_present || (active && current_norm == target_norm) {
                self.hotplug_retry = None;
            } else if now >= *due {
                let (plan, _) = self.hotplug_retry.take().unwrap();
                return Some(plan);
            }
        }

        // 3. 当前设备缺席待机满 5 s：
        // 若原期望设备已在线且未冷却，先尝试直接恢复它，避免先降级再切回的双切抖动；
        // 否则按「同名后缀 → 纯 USB 麦(仅采集) → 其他在线 USB」降级切换。
        let waited_enough = self
            .standby_since
            .is_some_and(|since| now.saturating_duration_since(since) >= AUTO_FALLBACK_WAIT);
        if !active && waited_enough {
            if !self.is_cooling(&self.preferred)
                && usb_devices
                    .iter()
                    .any(|d| d.supports(kind) && self.preferred_matches(&d.id))
            {
                return Some(PlannedSwitch {
                    kind,
                    target: self.preferred.clone(),
                    mode: SwitchMode::RestorePreferred,
                });
            }
            let candidates: Vec<&UsbAudioDevice> = usb_devices
                .iter()
                .filter(|d| d.supports(kind) && d.id != current_norm && !self.is_cooling(&d.id))
                .collect();
            if let Some(same_family) = candidates
                .iter()
                .copied()
                .find(|d| is_same_card_family(&self.preferred, &d.id))
            {
                return Some(PlannedSwitch {
                    kind,
                    target: same_family.id.clone(),
                    mode: SwitchMode::Fallback,
                });
            }
            if kind == DeviceKind::Capture {
                if let Some(mic) = candidates.iter().copied().find(|d| d.is_dedicated_mic()) {
                    return Some(PlannedSwitch {
                        kind,
                        target: mic.id.clone(),
                        mode: SwitchMode::Fallback,
                    });
                }
            }
            if let Some(other) = candidates.first() {
                return Some(PlannedSwitch {
                    kind,
                    target: other.id.clone(),
                    mode: SwitchMode::Fallback,
                });
            }
        }

        None
    }

    fn record_result(&mut self, plan: &PlannedSwitch, result: Result<(), &str>, now: Instant) {
        let key = strip_subdevice(&plan.target).to_string();
        match result {
            Ok(()) => {
                self.cooldowns.remove(&key);
                self.hotplug_retry = None;
                self.last_switch_error = None;
                self.standby_since = None;
                match plan.mode {
                    SwitchMode::RestorePreferred => {
                        self.degraded_to = None;
                    }
                    SwitchMode::AdoptNew => {
                        self.preferred = plan.target.clone();
                        self.degraded_to = None;
                    }
                    SwitchMode::Fallback => {
                        self.degraded_to = Some(plan.target.clone());
                    }
                }
            }
            Err(err) => {
                // 新插设备首次打开失败给 1 次短延迟重试（覆盖 udev 权限窗口）；再次失败则进 10 s 冷却。
                if matches!(plan.mode, SwitchMode::AdoptNew | SwitchMode::RestorePreferred)
                    && !self.is_cooling(&key)
                    && self.hotplug_retry.is_none()
                    && self.last_switch_error.is_none()
                {
                    self.hotplug_retry = Some((plan.clone(), now + HOTPLUG_RETRY_DELAY));
                } else {
                    self.hotplug_retry = None;
                }
                self.cooldowns.insert(key, now + AUTO_SWITCH_COOLDOWN);
                self.last_switch_error = Some(format!(
                    "pre {} auto-switch ({}): {err}",
                    plan.kind.as_str(),
                    plan.target
                ));
            }
        }
    }

    fn degraded_reasons(&self, kind: DeviceKind, current: &str, active: bool) -> Vec<String> {
        let mut reasons = Vec::new();
        let role = kind.as_str();
        if !active {
            reasons.push(format!("pre {role} standby: {current}"));
        } else if let Some(backup) = &self.degraded_to {
            if strip_subdevice(current) == backup {
                reasons.push(format!(
                    "pre {role} fallback: {backup} (preferred {})",
                    self.preferred
                ));
            }
        }
        if let Some(err) = &self.last_switch_error {
            reasons.push(err.clone());
        }
        reasons
    }
}

/// 真实 USB 音频设备热插拔与待机降级策略（采播两条路径独立追踪）。
pub struct AutoDevicePolicy {
    capture: ChannelTracker,
    playback: ChannelTracker,
    /// 上一轮观测到的在线 USB 采集/播放设备 ID 快照；`None` 表示首轮（仅建立基线，不触发新插切换）。
    known_usb_capture: Option<HashSet<String>>,
    known_usb_playback: Option<HashSet<String>>,
    /// 每次控制面改动设备基线或手动切设备时递增，用于丢弃锁外采集的过期 `PreStatus` 快照。
    epoch: u64,
    /// `restart pre` 异步停旧进程过渡期忽略旧 `startup_id`，避免把 `pre is shutting down` 误计入冷却。
    ignore_startup_id: Option<String>,
}

impl AutoDevicePolicy {
    pub fn new(capture_preferred: String, playback_preferred: String) -> Self {
        Self {
            capture: ChannelTracker::new(capture_preferred),
            playback: ChannelTracker::new(playback_preferred),
            known_usb_capture: None,
            known_usb_playback: None,
            epoch: 0,
            ignore_startup_id: None,
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn reset_from_config(
        &mut self,
        capture: String,
        playback: String,
        ignore_startup_id: Option<String>,
    ) {
        self.capture.reset(capture);
        self.playback.reset(playback);
        self.known_usb_capture = None;
        self.known_usb_playback = None;
        self.epoch = self.epoch.wrapping_add(1);
        self.ignore_startup_id = ignore_startup_id.filter(|id| !id.is_empty());
    }

    /// 停服恢复（非主动重载 TOML，例如模型导入后恢复服务）时清空热插拔基线与待机计时，保留期望主设备。
    pub fn reset_observation(&mut self) {
        self.known_usb_capture = None;
        self.known_usb_playback = None;
        self.capture.standby_since = None;
        self.playback.standby_since = None;
        self.capture.hotplug_retry = None;
        self.playback.hotplug_retry = None;
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub fn on_manual_switch(&mut self, kind: DeviceKind, device: String) {
        match kind {
            DeviceKind::Capture => self.capture.on_manual_switch(device),
            DeviceKind::Playback => self.playback.on_manual_switch(device),
        }
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub fn plan_switches(
        &mut self,
        pre: &PreStatus,
        capture_file_active: bool,
        usb_devices: &[UsbAudioDevice],
        now: Instant,
    ) -> Vec<PlannedSwitch> {
        if let Some(old_id) = &self.ignore_startup_id {
            if pre.startup_id == *old_id {
                return Vec::new();
            }
            self.ignore_startup_id = None;
        }
        let mut current_capture = HashSet::new();
        let mut current_playback = HashSet::new();
        for dev in usb_devices {
            if dev.has_capture {
                current_capture.insert(dev.id.clone());
            }
            if dev.has_playback {
                current_playback.insert(dev.id.clone());
            }
        }
        let fresh_capture: Vec<&UsbAudioDevice> = match &self.known_usb_capture {
            None => Vec::new(),
            Some(prev) => usb_devices
                .iter()
                .filter(|d| d.has_capture && !prev.contains(&d.id))
                .collect(),
        };
        let fresh_playback: Vec<&UsbAudioDevice> = match &self.known_usb_playback {
            None => Vec::new(),
            Some(prev) => usb_devices
                .iter()
                .filter(|d| d.has_playback && !prev.contains(&d.id))
                .collect(),
        };
        self.known_usb_capture = Some(current_capture);
        self.known_usb_playback = Some(current_playback);

        let mut plans = Vec::new();
        if !capture_file_active {
            if let Some(plan) = self.capture.plan(
                DeviceKind::Capture,
                &pre.capture_device,
                pre.capture_active,
                usb_devices,
                &fresh_capture,
                now,
            ) {
                plans.push(plan);
            }
        }
        if let Some(plan) = self.playback.plan(
            DeviceKind::Playback,
            &pre.playback_device,
            pre.playback_active,
            usb_devices,
            &fresh_playback,
            now,
        ) {
            plans.push(plan);
        }
        plans
    }

    pub fn record_result(&mut self, plan: &PlannedSwitch, result: Result<(), &str>, now: Instant) {
        match plan.kind {
            DeviceKind::Capture => self.capture.record_result(plan, result, now),
            DeviceKind::Playback => self.playback.record_result(plan, result, now),
        }
    }

    pub fn degraded_reasons(
        &self,
        capture_device: &str,
        capture_active: bool,
        capture_file_active: bool,
        playback_device: &str,
        playback_active: bool,
    ) -> Vec<String> {
        let mut reasons = Vec::new();
        if !capture_file_active {
            reasons.extend(self.capture.degraded_reasons(
                DeviceKind::Capture,
                capture_device,
                capture_active,
            ));
        }
        reasons.extend(self.playback.degraded_reasons(
            DeviceKind::Playback,
            playback_device,
            playback_active,
        ));
        reasons
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 主机可能无声卡：容忍空清单；有条目则字段必须完整、方向合法。
    #[test]
    fn lists_devices_with_valid_fields() {
        let devices = list().expect("ALSA 枚举应成功（无声卡时为空清单）");
        for device in &devices {
            assert!(!device.id.is_empty());
            assert!(!device.label.is_empty());
            assert!(
                device.kind == "capture" || device.kind == "playback",
                "非法方向：{}",
                device.kind
            );
        }
    }

    #[test]
    fn default_visibility_keeps_plughw_and_default() {
        assert!(is_default_visible("default"));
        assert!(is_default_visible("plughw:CARD=Loopback,DEV=1"));
        assert!(!is_default_visible("hw:CARD=Loopback,DEV=1"));
        assert!(!is_default_visible("dmix:CARD=APE,DEV=0"));
        assert!(!is_default_visible("sysdefault:CARD=APE"));
        assert!(!is_default_visible("null"));
    }

    fn fixture_visibility() -> DefaultVisibility {
        DefaultVisibility {
            drivers: HashMap::from([
                ("APE".to_string(), "tegra-ape".to_string()),
                ("HDA".to_string(), "tegra-hda".to_string()),
                ("Device".to_string(), "USB-Audio".to_string()),
                ("Loopback".to_string(), "Loopback".to_string()),
            ]),
            jacks: HashMap::from([("HDA".to_string(), HashMap::from([(3, false), (7, true)]))]),
            routed: HashMap::from([(
                "APE".to_string(),
                Routed {
                    capture: HashSet::from([0, 1]),
                    playback: HashSet::from([0, 1, 4]),
                },
            )]),
        }
    }

    #[test]
    fn default_visibility_hides_ape_and_unplugged_hdmi() {
        let visibility = fixture_visibility();
        let visible = |id: &str, kind: &str| visibility.visible(&entry(id, id, kind));
        assert!(visible("default", "capture"));
        assert!(visible("plughw:CARD=Loopback,DEV=1", "capture"));
        assert!(visible("plughw:CARD=Device,DEV=0", "capture"));
        // APE 采集只保留路由接通的 ADMAIF1/2（DEV=0/1）。
        assert!(visible("plughw:CARD=APE,DEV=0", "capture"));
        assert!(visible("plughw:CARD=APE,DEV=1", "capture"));
        assert!(!visible("plughw:CARD=APE,DEV=2", "capture"));
        assert!(!visible("plughw:CARD=APE,DEV=19", "capture"));
        // 方向独立：DEV=4 仅播放路径接通，采集隐藏、播放保留。
        assert!(!visible("plughw:CARD=APE,DEV=4", "capture"));
        assert!(visible("plughw:CARD=APE,DEV=4", "playback"));
        assert!(!visible("plughw:CARD=HDA,DEV=3", "playback"));
        assert!(visible("plughw:CARD=HDA,DEV=7", "playback"));
        // 没有 jack 控件信息的设备放行，避免枚举信息缺失时清空清单。
        assert!(visible("plughw:CARD=HDA,DEV=8", "playback"));
        assert!(!visible("hw:CARD=Device,DEV=0", "capture"));
    }

    #[test]
    fn routed_devices_reads_ape_mux_table() {
        let controls = vec![
            (MuxKind::Admaif, 1, "I2S2".to_string()),
            (MuxKind::Admaif, 2, "I2S4".to_string()),
            (MuxKind::Admaif, 3, "None".to_string()),
            (MuxKind::Admaif, 20, "None".to_string()),
            (MuxKind::I2s, 2, "ADMAIF1".to_string()),
            (MuxKind::I2s, 4, "ADMAIF2".to_string()),
            (MuxKind::Dspk, 1, "ADMAIF5".to_string()),
            (MuxKind::I2s, 1, "None".to_string()),
        ];
        let routed = routed_devices(&controls).expect("有 mux 控件时应给出路由表");
        assert_eq!(routed.capture, HashSet::from([0, 1]));
        assert_eq!(routed.playback, HashSet::from([0, 1, 4]));
    }

    #[test]
    fn routed_devices_requires_mux_controls() {
        assert!(routed_devices(&[]).is_none());
    }

    #[test]
    fn mux_control_matches_only_routing_controls() {
        assert_eq!(mux_control("ADMAIF10 Mux"), Some((MuxKind::Admaif, 10)));
        assert_eq!(mux_control("I2S2 Mux"), Some((MuxKind::I2s, 2)));
        assert_eq!(mux_control("DSPK1 Mux"), Some((MuxKind::Dspk, 1)));
        assert_eq!(mux_control("MIXER1 TX1 Mux"), None);
        assert_eq!(mux_control("ADMAIF1 Volume"), None);
        assert_eq!(mux_control("I2S2 BCLK Ratio"), None);
    }

    #[test]
    fn human_label_keeps_first_line_only() {
        assert_eq!(
            human_label("USB PnP Sound Device, USB Audio\nHardware device with all software conversions"),
            "USB PnP Sound Device, USB Audio"
        );
        assert_eq!(
            human_label("Loopback,   Loopback PCM"),
            "Loopback, Loopback PCM"
        );
        assert_eq!(human_label(" \nsecond line"), "");
    }

    #[test]
    fn parse_card_drivers_reads_proc_cards() {
        let text = " 0 [Loopback       ]: Loopback - Loopback\n                      Loopback [1]: 长名含方括号\n 1 [HDA            ]: tegra-hda - NVIDIA Jetson Orin Nano HDA\n";
        let drivers = parse_card_drivers(text);
        assert_eq!(drivers.get("Loopback").map(String::as_str), Some("Loopback"));
        assert_eq!(drivers.get("HDA").map(String::as_str), Some("tegra-hda"));
        assert_eq!(drivers.len(), 2);
    }

    #[test]
    fn parse_card_alias_reads_card_and_device() {
        assert_eq!(
            parse_card_alias("plughw:CARD=APE,DEV=3"),
            Some(("APE", Some(3)))
        );
        assert_eq!(
            parse_card_alias("plughw:CARD=Device,DEV=0,SUBDEV=2"),
            Some(("Device", Some(0)))
        );
        assert_eq!(parse_card_alias("plughw:CARD=Device"), Some(("Device", None)));
        assert_eq!(parse_card_alias("default"), None);
    }

    #[test]
    fn jack_pcm_parses_hdmi_controls() {
        assert_eq!(jack_pcm("HDMI/DP,pcm=3 Jack"), Some(3));
        assert_eq!(jack_pcm("HDMI/DP,pcm=9 Jack"), Some(9));
        assert_eq!(jack_pcm("IEC958 Playback Con Mask"), None);
        assert_eq!(jack_pcm("HDMI/DP,pcm= Jack"), None);
        assert_eq!(jack_pcm("HDMI/DP,pcm=3"), None);
    }

    fn ids_of(body: Vec<u8>) -> Vec<String> {
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        value["data"]["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|device| device["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// 接线验收：默认路径按可见性过滤，--all（visibility=None）留全量。
    /// 删掉筛选或忽略 all 都会使本测试失败。
    #[test]
    fn list_reply_filters_default_and_keeps_all() {
        let enumerate = || {
            Ok(vec![
                entry("default", "Default", "capture"),
                entry("plughw:CARD=APE,DEV=0", "APE", "capture"),
                entry("plughw:CARD=APE,DEV=5", "APE", "capture"),
                entry("plughw:CARD=Device,DEV=0", "USB", "capture"),
                entry("hw:CARD=X,DEV=0", "X", "capture"),
                entry("dmix:CARD=X,DEV=0", "X", "playback"),
            ])
        };
        let (body, shutdown) = reply_with(enumerate, Some(&fixture_visibility()));
        assert!(!shutdown);
        assert_eq!(
            ids_of(body),
            vec![
                "default",
                "plughw:CARD=APE,DEV=0",
                "plughw:CARD=Device,DEV=0"
            ]
        );
        let (body, _) = reply_with(enumerate, None);
        assert_eq!(ids_of(body).len(), 6);
    }

    /// 公共入口的 all 分派不探测硬件，完整清单原样返回。
    #[test]
    fn list_reply_all_returns_complete_list() {
        let enumerate = || {
            Ok(vec![
                entry("default", "Default", "capture"),
                entry("hw:CARD=X,DEV=0", "X", "capture"),
                entry("plughw:CARD=APE,DEV=5", "APE", "capture"),
            ])
        };
        let (body, shutdown) = list_reply(true, enumerate);
        assert!(!shutdown);
        assert_eq!(
            ids_of(body),
            vec!["default", "hw:CARD=X,DEV=0", "plughw:CARD=APE,DEV=5"]
        );
    }

    #[test]
    fn list_reply_propagates_enumerate_error() {
        let enumerate = || Err((ctl::CODE_INTERNAL.to_string(), "boom".to_string()));
        let (body, shutdown) = list_reply(true, enumerate);
        assert!(!shutdown);
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["status"], "error");
        assert_eq!(value["reason"], "boom");
    }

    #[test]
    fn strip_subdevice_removes_only_numeric_suffix() {
        assert_eq!(
            strip_subdevice("plughw:CARD=Loopback,DEV=1,SUBDEV=2"),
            "plughw:CARD=Loopback,DEV=1"
        );
        assert_eq!(
            strip_subdevice("plughw:CARD=Loopback,DEV=1"),
            "plughw:CARD=Loopback,DEV=1"
        );
        assert_eq!(strip_subdevice("default"), "default");
        assert_eq!(
            strip_subdevice("plughw:CARD=X,DEV=0,SUBDEV=abc"),
            "plughw:CARD=X,DEV=0,SUBDEV=abc"
        );
    }

    fn usb(id: &str, has_capture: bool, has_playback: bool) -> UsbAudioDevice {
        UsbAudioDevice {
            id: id.to_string(),
            has_capture,
            has_playback,
        }
    }

    fn pre_snapshot(
        capture_device: &str,
        capture_active: bool,
        playback_device: &str,
        playback_active: bool,
    ) -> PreStatus {
        serde_json::from_value(json!({
            "state": "running",
            "route": "direct",
            "mute": false,
            "capture_device": capture_device,
            "playback_device": playback_device,
            "capture_active": capture_active,
            "playback_active": playback_active,
            "frames_captured": 0,
            "frames_played": 0,
            "frames_dropped": 0,
            "queue_depth": 0,
            "consumer_drops": {},
            "last_error": null,
            "version": "0.1.0"
        }))
        .unwrap()
    }

    #[test]
    fn collect_usb_audio_keeps_only_usb_plughw_and_merges_directions() {
        let cards = "\
 0 [MIC            ]: USB-Audio - HK MIC\n\
 1 [Device         ]: USB-Audio - USB PnP Sound Device\n\
 2 [Loopback       ]: Loopback - Loopback\n\
 3 [HDA            ]: tegra-hda - NVIDIA Jetson Orin Nano HDA\n\
 4 [APE            ]: tegra-ape - NVIDIA Jetson Orin Nano APE\n";
        let drivers = parse_card_drivers(cards);
        let devices = vec![
            entry("default", "Default", "capture"),
            entry("hw:CARD=MIC,DEV=0", "HK MIC", "capture"),
            entry("plughw:CARD=MIC,DEV=0", "HK MIC", "capture"),
            entry("plughw:CARD=Device,DEV=0", "USB PnP", "capture"),
            entry("plughw:CARD=Device,DEV=0", "USB PnP", "playback"),
            entry("plughw:CARD=Loopback,DEV=0", "Loopback", "capture"),
            entry("plughw:CARD=HDA,DEV=3", "HDMI", "playback"),
            entry("plughw:CARD=APE,DEV=0", "APE", "playback"),
        ];
        let usb_list = collect_usb_audio(&devices, &drivers, &HashMap::new());
        assert_eq!(
            usb_list,
            vec![
                usb("plughw:CARD=Device,DEV=0", true, true),
                usb("plughw:CARD=MIC,DEV=0", true, false),
            ]
        );
    }

    #[test]
    fn card_family_matches_numeric_replug_suffix_only() {
        assert!(is_same_card_family(
            "plughw:CARD=MIC,DEV=0",
            "plughw:CARD=MIC_1,DEV=0"
        ));
        assert!(is_same_card_family(
            "plughw:CARD=MIC_1,DEV=0",
            "plughw:CARD=MIC_2,DEV=0"
        ));
        assert!(!is_same_card_family(
            "plughw:CARD=MIC,DEV=0",
            "plughw:CARD=MIC_1,DEV=1"
        ));
        assert!(!is_same_card_family(
            "plughw:CARD=MIC,DEV=0",
            "plughw:CARD=MIC_pro,DEV=0"
        ));
        assert!(!is_same_card_family("default", "plughw:CARD=MIC,DEV=0"));
    }

    #[test]
    fn auto_policy_waits_5s_falls_back_by_priority_and_restores_preferred() {
        let t0 = Instant::now();
        let mic = "plughw:CARD=MIC,DEV=0";
        let mic1 = "plughw:CARD=MIC_1,DEV=0";
        let dongle = "plughw:CARD=Device,DEV=0";
        let mut policy = AutoDevicePolicy::new(mic.to_string(), dongle.to_string());

        // 首轮：仅建立基线；MIC 缺失进入待机，但未满 5 s 不降级。
        let only_dongle = vec![usb(dongle, true, true)];
        let standby = pre_snapshot(mic, false, dongle, true);
        assert!(policy
            .plan_switches(&standby, false, &only_dongle, t0)
            .is_empty());
        assert!(policy
            .plan_switches(
                &standby,
                false,
                &only_dongle,
                t0 + Duration::from_secs(4)
            )
            .is_empty());
        assert_eq!(
            policy.degraded_reasons(mic, false, false, dongle, true),
            vec![format!("pre capture standby: {mic}")]
        );

        // 满 5 s 且存在 MIC_1 与二合一小尾巴：优先切同名家族 MIC_1（降级态保留 preferred=MIC）。
        let with_mic1 = vec![usb(dongle, true, true), usb(mic1, true, false)];
        let plans = policy.plan_switches(
            &pre_snapshot(mic, false, dongle, true),
            false,
            &with_mic1,
            t0 + Duration::from_secs(5),
        );
        assert_eq!(
            plans,
            vec![PlannedSwitch {
                kind: DeviceKind::Capture,
                target: mic1.to_string(),
                mode: SwitchMode::Fallback,
            }]
        );
        policy.record_result(&plans[0], Ok(()), t0 + Duration::from_secs(5));
        assert_eq!(
            policy.degraded_reasons(mic1, true, false, dongle, true),
            vec![format!("pre capture fallback: {mic1} (preferred {mic})")]
        );

        // 降级态下备用设备自己闪断重插：保持 Fallback，不覆盖原 preferred=MIC。
        let without_mic1 = vec![usb(dongle, true, true)];
        assert!(policy
            .plan_switches(
                &pre_snapshot(mic1, false, dongle, true),
                false,
                &without_mic1,
                t0 + Duration::from_secs(6),
            )
            .is_empty());
        let replug_backup = policy.plan_switches(
            &pre_snapshot(mic1, false, dongle, true),
            false,
            &with_mic1,
            t0 + Duration::from_secs(7),
        );
        assert_eq!(
            replug_backup,
            vec![PlannedSwitch {
                kind: DeviceKind::Capture,
                target: mic1.to_string(),
                mode: SwitchMode::Fallback,
            }]
        );
        policy.record_result(&replug_backup[0], Ok(()), t0 + Duration::from_secs(7));
        assert_eq!(
            policy.degraded_reasons(mic1, true, false, dongle, true),
            vec![format!("pre capture fallback: {mic1} (preferred {mic})")]
        );

        // 原主麦 MIC 插回：自动切回 MIC 并清除降级。
        let restored_list = vec![
            usb(dongle, true, true),
            usb(mic, true, false),
            usb(mic1, true, false),
        ];
        let back = policy.plan_switches(
            &pre_snapshot(mic1, true, dongle, true),
            false,
            &restored_list,
            t0 + Duration::from_secs(8),
        );
        assert_eq!(
            back,
            vec![PlannedSwitch {
                kind: DeviceKind::Capture,
                target: mic.to_string(),
                mode: SwitchMode::RestorePreferred,
            }]
        );
        policy.record_result(&back[0], Ok(()), t0 + Duration::from_secs(8));
        assert!(policy
            .degraded_reasons(mic, true, false, dongle, true)
            .is_empty());
    }

    #[test]
    fn auto_policy_hotplug_adopts_new_mic_and_does_not_steal_mic_on_dongle_replug() {
        let t0 = Instant::now();
        let mic = "plughw:CARD=MIC,DEV=0";
        let yeti = "plughw:CARD=Yeti,DEV=0";
        let dongle = "plughw:CARD=Device,DEV=0";
        let spk2 = "plughw:CARD=Spk2,DEV=0";
        let mut policy = AutoDevicePolicy::new(mic.to_string(), dongle.to_string());

        // 首轮基线：HK MIC 与小尾巴都在。
        let both = vec![usb(dongle, true, true), usb(mic, true, false)];
        assert!(policy
            .plan_switches(&pre_snapshot(mic, true, dongle, true), false, &both, t0)
            .is_empty());

        // 拔掉再插回二合一音箱小尾巴（或插新二合一音箱 Spk2）：只切播放输出，不抢正常工作的独立麦 HK MIC。
        let with_spk2 = vec![
            usb(dongle, true, true),
            usb(mic, true, false),
            usb(spk2, true, true),
        ];
        let plans = policy.plan_switches(
            &pre_snapshot(mic, true, dongle, true),
            false,
            &with_spk2,
            t0 + Duration::from_secs(2),
        );
        assert_eq!(
            plans,
            vec![PlannedSwitch {
                kind: DeviceKind::Playback,
                target: spk2.to_string(),
                mode: SwitchMode::AdoptNew,
            }]
        );
        policy.record_result(&plans[0], Ok(()), t0 + Duration::from_secs(2));

        // 插一支新的纯 USB 麦 Yeti：直接切输入并采纳为新主麦（不会下一秒被 HK MIC 抢回）。
        let with_yeti = vec![
            usb(dongle, true, true),
            usb(mic, true, false),
            usb(spk2, true, true),
            usb(yeti, true, false),
        ];
        let mic_plans = policy.plan_switches(
            &pre_snapshot(mic, true, spk2, true),
            false,
            &with_yeti,
            t0 + Duration::from_secs(4),
        );
        assert_eq!(
            mic_plans,
            vec![PlannedSwitch {
                kind: DeviceKind::Capture,
                target: yeti.to_string(),
                mode: SwitchMode::AdoptNew,
            }]
        );
        policy.record_result(&mic_plans[0], Ok(()), t0 + Duration::from_secs(4));
        assert!(policy
            .plan_switches(
                &pre_snapshot(yeti, true, spk2, true),
                false,
                &with_yeti,
                t0 + Duration::from_secs(5),
            )
            .is_empty());
        assert!(policy
            .degraded_reasons(yeti, true, false, spk2, true)
            .is_empty());
    }

    #[test]
    fn auto_policy_handles_cooldown_hotplug_retry_subdev_and_restart_guard() {
        let t0 = Instant::now();
        let mic = "plughw:CARD=MIC,DEV=0";
        let mic_subdev = "plughw:CARD=MIC,DEV=0,SUBDEV=0";
        let yeti = "plughw:CARD=Yeti,DEV=0";
        let dongle = "plughw:CARD=Device,DEV=0";
        let mut policy = AutoDevicePolicy::new(mic_subdev.to_string(), dongle.to_string());

        // capture_file 激活时采集侧跳过自动切换与待机告警。
        let only_dongle = vec![usb(dongle, true, true)];
        assert!(policy
            .plan_switches(
                &pre_snapshot("test.wav", false, dongle, true),
                true,
                &only_dongle,
                t0
            )
            .is_empty());
        assert!(policy
            .plan_switches(
                &pre_snapshot("test.wav", false, dongle, true),
                true,
                &only_dongle,
                t0 + Duration::from_secs(6)
            )
            .is_empty());
        assert!(policy
            .degraded_reasons("test.wav", false, true, dongle, true)
            .is_empty());

        // 自动降级目标失败进入 10 s 冷却并保留可查询原因，冷却期满才重试。
        assert!(policy
            .plan_switches(
                &pre_snapshot(mic_subdev, false, dongle, true),
                false,
                &only_dongle,
                t0 + Duration::from_secs(6)
            )
            .is_empty());
        let fail_plan = policy.plan_switches(
            &pre_snapshot(mic_subdev, false, dongle, true),
            false,
            &only_dongle,
            t0 + Duration::from_secs(11),
        );
        assert_eq!(fail_plan.len(), 1);
        policy.record_result(&fail_plan[0], Err("EBUSY"), t0 + Duration::from_secs(11));
        assert!(policy
            .degraded_reasons(mic_subdev, false, false, dongle, true)
            .iter()
            .any(|r| r.contains("EBUSY")));
        assert!(policy
            .plan_switches(
                &pre_snapshot(mic_subdev, false, dongle, true),
                false,
                &only_dongle,
                t0 + Duration::from_secs(20),
            )
            .is_empty());
        let retry_plan = policy.plan_switches(
            &pre_snapshot(mic_subdev, false, dongle, true),
            false,
            &only_dongle,
            t0 + Duration::from_secs(21),
        );
        assert_eq!(retry_plan.len(), 1);

        // 带 SUBDEV 的原主麦插回：首次打开失败（udev 竞态）后 2 s 单次重试，再次失败按归一化键冷却不再死撞。
        let both = vec![usb(dongle, true, true), usb(mic, true, false)];
        let wake_plan = policy.plan_switches(
            &pre_snapshot(mic_subdev, false, dongle, true),
            false,
            &both,
            t0 + Duration::from_secs(22),
        );
        assert_eq!(
            wake_plan,
            vec![PlannedSwitch {
                kind: DeviceKind::Capture,
                target: mic_subdev.to_string(),
                mode: SwitchMode::RestorePreferred,
            }]
        );
        policy.record_result(&wake_plan[0], Ok(()), t0 + Duration::from_secs(22));

        // 新插纯 USB 麦首次打开失败（udev 权限竞态）：2 s 后自动重试 1 次成功。
        let with_yeti = vec![
            usb(dongle, true, true),
            usb(mic, true, false),
            usb(yeti, true, false),
        ];
        let hotplug = policy.plan_switches(
            &pre_snapshot(mic_subdev, true, dongle, true),
            false,
            &with_yeti,
            t0 + Duration::from_secs(23),
        );
        assert_eq!(
            hotplug,
            vec![PlannedSwitch {
                kind: DeviceKind::Capture,
                target: yeti.to_string(),
                mode: SwitchMode::AdoptNew,
            }]
        );
        policy.record_result(&hotplug[0], Err("EACCES"), t0 + Duration::from_secs(23));
        assert!(policy
            .plan_switches(
                &pre_snapshot(mic_subdev, true, dongle, true),
                false,
                &with_yeti,
                t0 + Duration::from_secs(24),
            )
            .is_empty());
        let hotplug_retry = policy.plan_switches(
            &pre_snapshot(mic_subdev, true, dongle, true),
            false,
            &with_yeti,
            t0 + Duration::from_secs(25),
        );
        assert_eq!(hotplug_retry, hotplug);
        policy.record_result(&hotplug_retry[0], Ok(()), t0 + Duration::from_secs(25));
        assert!(policy
            .degraded_reasons(yeti, true, false, dongle, true)
            .is_empty());

        // 用户手动切换到 dongle 后尊重用户选择：早已在线的 MIC/Yeti 不会强行抢回。
        policy.on_manual_switch(DeviceKind::Capture, dongle.to_string());
        assert!(policy
            .plan_switches(
                &pre_snapshot(dongle, true, dongle, true),
                false,
                &with_yeti,
                t0 + Duration::from_secs(26),
            )
            .is_empty());

        // restart pre 异步退出过渡期忽略旧 startup_id，新 startup_id 上线后才建立基线。
        policy.reset_from_config(
            mic.to_string(),
            dongle.to_string(),
            Some("old-boot".to_string()),
        );
        let mut old_pre = pre_snapshot(mic, false, dongle, true);
        old_pre.startup_id = "old-boot".to_string();
        assert!(policy
            .plan_switches(&old_pre, false, &only_dongle, t0 + Duration::from_secs(27))
            .is_empty());
        assert!(policy.known_usb_capture.is_none());

        let mut new_pre = pre_snapshot(mic, false, dongle, true);
        new_pre.startup_id = "new-boot".to_string();
        assert!(policy
            .plan_switches(&new_pre, false, &only_dongle, t0 + Duration::from_secs(28))
            .is_empty());
        assert!(policy.known_usb_capture.is_some());
    }
}