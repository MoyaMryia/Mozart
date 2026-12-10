//! ALSA 采集硬件混音器封装（SPEC-02）：按声卡控制端读取/调节硬件采集增益与 AGC 开关。
//! 绝不进入实时音频线程；只在启动探测、热切采集设备成功或响应控制命令时按需开关 Mixer。

use alsa::mixer::{Mixer, Selem, SelemChannelId};
use alsa::pcm::PCM;
use mozart_core::ctl::schema::{MicMixerSetRequest, PreMicMixerStatus};

const CAPTURE_SELEM_PRIORITY: &[&str] = &[
    "Mic",
    "Capture",
    "Internal Mic",
    "Headset Mic",
    "Digital",
];

fn extract_card_token(device: &str) -> Option<String> {
    if let Some(pos) = device.find("CARD=") {
        let rest = &device[pos + 5..];
        let name: String = rest
            .chars()
            .take_while(|&ch| ch != ',' && ch != ':' && ch != '\0')
            .collect();
        if !name.is_empty() {
            return Some(format!("CARD={name}"));
        }
    }
    for prefix in ["hw:", "plughw:"] {
        if let Some(rest) = device.strip_prefix(prefix) {
            let head = rest.split(',').next().unwrap_or("");
            if !head.is_empty() && head.chars().all(|ch| ch.is_ascii_digit()) {
                return Some(head.to_string());
            }
        }
    }
    None
}

/// 从已打开的 PCM 句柄或配置设备名推导 ALSA Mixer 控制入口（`hw:<id>` / `hw:CARD=<name>`）。
/// 虚拟设备（如 `null`）无物理声卡时返回 `None`。
pub fn card_ctl_from_device(pcm: Option<&PCM>, device: &str) -> Option<(String, String)> {
    if let Some(pcm) = pcm {
        if let Ok(info) = pcm.info() {
            let card = info.get_card();
            if card >= 0 {
                let label = info
                    .get_name()
                    .ok()
                    .map(str::to_string)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("card {card}"));
                return Some((format!("hw:{card}"), label));
            }
        }
    }
    extract_card_token(device).map(|tok| {
        let label = tok.strip_prefix("CARD=").unwrap_or(&tok).to_string();
        (format!("hw:{tok}"), label)
    })
}

pub fn linear_gain(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

fn find_capture_volume_selem<'a>(mixer: &'a Mixer) -> Option<Selem<'a>> {
    let mut best: Option<(usize, Selem<'a>)> = None;
    for elem in mixer.iter() {
        let Some(selem) = Selem::new(elem) else {
            continue;
        };
        if !selem.has_capture_volume() {
            continue;
        }
        let id = selem.get_id();
        let name = id.get_name().unwrap_or("");
        let rank = CAPTURE_SELEM_PRIORITY
            .iter()
            .position(|&candidate| candidate.eq_ignore_ascii_case(name))
            .unwrap_or(CAPTURE_SELEM_PRIORITY.len());
        match &best {
            Some((best_rank, _)) if *best_rank <= rank => {}
            _ => best = Some((rank, selem)),
        }
    }
    best.map(|(_, s)| s)
}

fn find_agc_selem<'a>(mixer: &'a Mixer) -> Option<Selem<'a>> {
    for elem in mixer.iter() {
        let Some(selem) = Selem::new(elem) else {
            continue;
        };
        if selem
            .get_id()
            .get_name()
            .is_ok_and(|name| name.eq_ignore_ascii_case("Auto Gain Control"))
        {
            return Some(selem);
        }
    }
    None
}

fn capture_channel(selem: &Selem<'_>) -> SelemChannelId {
    for ch in [
        SelemChannelId::FrontLeft,
        SelemChannelId::FrontRight,
        SelemChannelId::Unknown,
    ] {
        if selem.has_capture_channel(ch) {
            return ch;
        }
    }
    SelemChannelId::FrontLeft
}

fn read_agc(selem: &Selem<'_>) -> (bool, Option<bool>, Option<String>) {
    if selem.has_capture_switch() {
        let ch = capture_channel(selem);
        return match selem.get_capture_switch(ch) {
            Ok(v) => (true, Some(v != 0), None),
            Err(err) => (true, None, Some(format!("read capture AGC: {err}"))),
        };
    }
    if selem.has_playback_switch() {
        return match selem.get_playback_switch(SelemChannelId::FrontLeft) {
            Ok(v) => (true, Some(v != 0), None),
            Err(err) => (true, None, Some(format!("read capture AGC: {err}"))),
        };
    }
    (false, None, None)
}

fn set_error_if_empty(target: &mut Option<String>, msg: String) {
    if target.is_none() {
        *target = Some(msg);
    }
}

pub(crate) fn volume_percent_from_raw(raw: i64, min: i64, max: i64) -> Option<u8> {
    if max <= min {
        return None;
    }
    let span = i128::from(max) - i128::from(min);
    let num = (i128::from(raw) - i128::from(min)) * 100 + span / 2;
    Some((num / span).clamp(0, 100) as u8)
}

pub(crate) fn raw_volume_from_percent(pct: u8, min: i64, max: i64) -> Option<i64> {
    if max <= min {
        return None;
    }
    let span = i128::from(max) - i128::from(min);
    let target = i128::from(min) + (span * i128::from(pct.min(100)) + 50) / 100;
    Some(target as i64)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ProbeSnapshot {
    pub status: PreMicMixerStatus,
    pub raw_range: Option<(i64, i64, i64)>,
    pub control_name: Option<String>,
}

fn read_snapshot_from_mixer(mixer: &Mixer, card_label: Option<&str>) -> ProbeSnapshot {
    let mut status = PreMicMixerStatus {
        card_name: card_label.map(str::to_string),
        ..Default::default()
    };
    let mut raw_range = None;
    let mut control_name = None;
    if let Some(selem) = find_capture_volume_selem(mixer) {
        control_name = selem.get_id().get_name().ok().map(str::to_string);
        let (min, max) = selem.get_capture_volume_range();
        let ch = capture_channel(&selem);
        if max > min {
            match selem.get_capture_volume(ch) {
                Ok(raw) => {
                    if let Some(pct) = volume_percent_from_raw(raw, min, max) {
                        status.supported = true;
                        status.volume_percent = Some(pct);
                        raw_range = Some((raw, min, max));
                    }
                }
                Err(err) => set_error_if_empty(&mut status.error, format!("read capture volume: {err}")),
            }
        }
        let (min_db, max_db) = selem.get_capture_db_range();
        if max_db.0 >= min_db.0 && (min_db.0 != 0 || max_db.0 != 0) {
            match selem.get_capture_vol_db(ch) {
                Ok(cur_db) => {
                    status.min_db = Some(min_db.to_db());
                    status.max_db = Some(max_db.to_db());
                    status.gain_db = Some(cur_db.to_db());
                }
                Err(err) => set_error_if_empty(&mut status.error, format!("read capture dB: {err}")),
            }
        }
    }
    if let Some(agc) = find_agc_selem(mixer) {
        let (supported, enabled, err) = read_agc(&agc);
        status.agc_supported = supported;
        status.agc_enabled = enabled;
        if let Some(msg) = err {
            set_error_if_empty(&mut status.error, msg);
        }
    }
    ProbeSnapshot {
        status,
        raw_range,
        control_name,
    }
}

pub(crate) fn format_mixer_summary(ctl: Option<&str>, snap: &ProbeSnapshot) -> String {
    let status = &snap.status;
    let ctl_str = ctl.unwrap_or("none");
    let card_str = status.card_name.as_deref().unwrap_or("unknown");
    let ctrl_str = snap.control_name.as_deref().unwrap_or("unknown");
    let vol_str = status
        .volume_percent
        .map_or_else(|| "n/a".to_string(), |v| format!("{v}%"));
    let db_str = status
        .gain_db
        .map_or_else(|| "n/a".to_string(), |db| format!("{db:+.2} dB"));
    let db_range_str = match (status.min_db, status.max_db) {
        (Some(lo), Some(hi)) => format!("{lo:+.2}..{hi:+.2} dB"),
        _ => "n/a".to_string(),
    };
    let raw_str = match snap.raw_range {
        Some((raw, min, max)) => format!("{raw}/{min}..{max}"),
        None => "n/a".to_string(),
    };
    let agc_str = if status.agc_supported {
        match status.agc_enabled {
            Some(true) => "on",
            Some(false) => "off",
            None => "unknown",
        }
    } else {
        "unsupported"
    };
    format!(
        "ctl={ctl_str} card={card_str:?} control={ctrl_str:?} volume={vol_str} gain_db={db_str} range_db={db_range_str} raw={raw_str} agc={agc_str}"
    )
}

/// 读取采集卡混音器详细快照（供控制/日志路径使用）。
pub(crate) fn probe_detailed(ctl_name: Option<&str>, card_label: Option<&str>) -> ProbeSnapshot {
    let Some(ctl) = ctl_name else {
        return ProbeSnapshot::default();
    };
    match Mixer::new(ctl, false) {
        Ok(mixer) => read_snapshot_from_mixer(&mixer, card_label),
        Err(err) => ProbeSnapshot {
            status: PreMicMixerStatus {
                supported: false,
                card_name: card_label.map(str::to_string),
                error: Some(format!("mixer open ({ctl}): {err}")),
                ..Default::default()
            },
            raw_range: None,
            control_name: None,
        },
    }
}

/// 读取采集卡混音器快照；无物理声卡时返回 `supported = false`。
#[allow(dead_code)]
pub fn probe(ctl_name: Option<&str>, card_label: Option<&str>) -> PreMicMixerStatus {
    probe_detailed(ctl_name, card_label).status
}

/// 调节当前采集卡硬件增益与 AGC 开关，并返回更新后快照（调用方须先校验请求合法性）。
pub fn apply(
    ctl_name: &str,
    card_label: Option<&str>,
    request: &MicMixerSetRequest,
) -> Result<PreMicMixerStatus, String> {
    let mixer = Mixer::new(ctl_name, false).map_err(|err| format!("mixer open ({ctl_name}): {err}"))?;
    if let Some(pct) = request.volume_percent {
        let selem = find_capture_volume_selem(&mixer)
            .ok_or_else(|| format!("capture device {ctl_name} has no hardware capture volume"))?;
        let (min, max) = selem.get_capture_volume_range();
        let target = raw_volume_from_percent(pct, min, max)
            .ok_or_else(|| format!("capture device {ctl_name} has fixed capture volume"))?;
        selem
            .set_capture_volume_all(target)
            .map_err(|err| format!("set capture volume: {err}"))?;
    }
    if let Some(agc_on) = request.agc_enabled {
        let selem = find_agc_selem(&mixer)
            .ok_or_else(|| format!("capture device {ctl_name} has no hardware AGC switch"))?;
        let val = i32::from(agc_on);
        if selem.has_capture_switch() {
            selem
                .set_capture_switch_all(val)
                .map_err(|err| format!("set capture AGC: {err}"))?;
        } else if selem.has_playback_switch() {
            selem
                .set_playback_switch_all(val)
                .map_err(|err| format!("set capture AGC: {err}"))?;
        } else {
            return Err(format!("capture device {ctl_name} AGC switch is read-only"));
        }
    }
    Ok(read_snapshot_from_mixer(&mixer, card_label).status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_ctl_parses_alsa_card_names_and_skips_virtual() {
        assert_eq!(
            card_ctl_from_device(None, "plughw:CARD=Audio,DEV=0"),
            Some(("hw:CARD=Audio".to_string(), "Audio".to_string()))
        );
        assert_eq!(
            card_ctl_from_device(None, "hw:3,0"),
            Some(("hw:3".to_string(), "3".to_string()))
        );
        assert_eq!(card_ctl_from_device(None, "null"), None);
        assert_eq!(card_ctl_from_device(None, "default"), None);
    }

    #[test]
    fn probe_none_reports_unsupported_and_linear_gain_scales_db() {
        assert!(!probe(None, None).supported);
        assert!((linear_gain(0.0) - 1.0).abs() < 1e-6);
        assert!((linear_gain(-6.0) - 0.501187).abs() < 1e-4);
        assert!((linear_gain(6.0) - 1.995262).abs() < 1e-4);
    }

    #[test]
    fn hk_mic_dual_gain_math_and_roundtrip() {
        let (min, max) = (0, 3996);
        assert_eq!(raw_volume_from_percent(0, min, max), Some(0));
        assert_eq!(volume_percent_from_raw(0, min, max), Some(0));

        assert_eq!(raw_volume_from_percent(9, min, max), Some(360));
        assert_eq!(volume_percent_from_raw(360, min, max), Some(9));

        assert_eq!(raw_volume_from_percent(60, min, max), Some(2398));
        assert_eq!(volume_percent_from_raw(2398, min, max), Some(60));

        assert_eq!(raw_volume_from_percent(100, min, max), Some(3996));
        assert_eq!(volume_percent_from_raw(3996, min, max), Some(100));

        // 0..=100 完整单调往返一致。
        let mut prev_raw = -1;
        for pct in 0u8..=100 {
            let raw = raw_volume_from_percent(pct, min, max).unwrap();
            assert!(raw > prev_raw, "pct {pct}: raw {raw} <= prev {prev_raw}");
            assert_eq!(volume_percent_from_raw(raw, min, max), Some(pct));
            prev_raw = raw;
        }

        // 越界钳位与非法区间。
        assert_eq!(volume_percent_from_raw(-100, min, max), Some(0));
        assert_eq!(volume_percent_from_raw(5000, min, max), Some(100));
        assert_eq!(raw_volume_from_percent(150, min, max), Some(3996));
        assert_eq!(volume_percent_from_raw(0, 10, 10), None);
        assert_eq!(volume_percent_from_raw(0, 20, 10), None);
        assert_eq!(raw_volume_from_percent(50, 10, 10), None);
        assert_eq!(raw_volume_from_percent(50, 20, 10), None);
    }

    #[test]
    fn format_mixer_summary_includes_key_fields() {
        let snap = ProbeSnapshot {
            status: PreMicMixerStatus {
                supported: true,
                card_name: Some("USB Audio".to_string()),
                volume_percent: Some(9),
                gain_db: Some(1.40625),
                min_db: Some(0.0),
                max_db: Some(15.6),
                agc_supported: false,
                agc_enabled: None,
                error: None,
            },
            raw_range: Some((360, 0, 3996)),
            control_name: Some("Mic".to_string()),
        };
        let text = format_mixer_summary(Some("hw:1"), &snap);
        assert!(text.contains("ctl=hw:1"));
        assert!(text.contains("card=\"USB Audio\""));
        assert!(text.contains("control=\"Mic\""));
        assert!(text.contains("volume=9%"));
        assert!(text.contains("raw=360/0..3996"));
        assert!(text.contains("agc=unsupported"));
    }
}
