//! 音频设备枚举（SPEC-04）：ALSA `snd_device_name_hint` 按需查询，不缓存
//! （USB 插拔）。pre 只打开配置的设备，不做枚举。
//!
//! 默认清单在 `default` 与 `plughw:` 之上隐藏未接入的设备：
//! `tegra-ape` 只保留 mixer 路由接通的 ADMAIF 通道，jack 为 off 的设备隐藏。
//! 标签取 ALSA 描述首行，不带别名类型后缀。

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::sync::Once;

use alsa::ctl::ElemIface;
use alsa::device_name::HintIter;
use alsa::hctl::HCtl;
use alsa::mixer::{Mixer, Selem, SelemChannelId};
use alsa::Direction;
use mozart_core::ctl;
use mozart_core::ctl::schema::{self, DeviceEntry};
use serde_json::json;

/// 板内音频总线的 ALSA 驱动名：APE 的 ADMAIF 通道按 mixer 路由判断是否接入。
const INTERNAL_DRIVERS: &[&str] = &["tegra-ape"];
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
    let mut mixer = Mixer::new(&format!("hw:CARD={card}"), false).ok()?;
    mixer.load().ok()?;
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
}