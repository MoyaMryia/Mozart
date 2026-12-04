# RVC 3 s 闭环校准离线仿真与实测资产验证报告

日期：2026-12-04。对应仿真工具：`tools/simulate_rvc_calibrate.py`。

## 1. 复现命令与验证环境

- 宿主机环境：`python3` + `numpy` + `/usr/bin/ffmpeg`（零网络、零额外安装），直接解析真实 FAISS `IndexIVFFlat`（`IwFl`, `d=768`, `L2`, `nprobe=1`）二进制索引并精确复现 `rvc/src/rvc/feature_extractor.cpp`（48 Hz HPF + HTK Slaney log-mel）、`rvc/src/rvc/index_search.cpp`（`kNeighbours=8` 平方反距离加权）、`rvc/src/rvc/inferencer.cpp`（`f0_to_pitch`、`apply_realtime_protect`、`apply_realtime_rms_mix_and_limit` / `limit_peak`）与 `rvc/src/rvc/sculptor.cpp`（`SculptorParams` 强校验）核心数值路径。
- 执行命令：

```bash
# 1. 运行内置 21 场景确定性闭环校准验证套件（S1..S12 + S13..S21 边界回归）
python3 tools/simulate_rvc_calibrate.py
python3 tools/simulate_rvc_calibrate.py --json

# 2. 外部真实干声 WAV + 真实 FAISS .index 验证示例（路径以占位符表示）
python3 tools/simulate_rvc_calibrate.py --wav <wav-path> --start-s 0 --duration-s 3 \
  --index <index-path> --target-f0 228 --gender 1 --json
python3 tools/simulate_rvc_calibrate.py --wav <wav-path> --start-s 0 --duration-s 3 \
  --no-index --target-f0 228 --gender 1 --json
python3 tools/simulate_rvc_calibrate.py --wav <wav-path> --start-s 0 --duration-s 3 \
  --index <index-path> --target-f0 228 --gender 1 --noise-snr-db 5 --json
python3 tools/simulate_rvc_calibrate.py --wav <wav-path> --start-s 3 --duration-s 3 \
  --index <index-path> --sculptor-json /nonexistent/sculptor.json --json
```

## 2. 21 场景确定性套件量化结果

21 场景套件全部通过（`Suite status: ALL PASSED`，退出码 `0`）：

| 场景 | 说明 | 返回码 (HTTP) | `pitch_shift` | `index_rate` | `protect` | `rms_mix_rate` | `user_f0` / `target_f0` (Hz) | `voiced_frames` (`s`) | `peak` / `noise` (dBFS) | `snr_db` | `has_index` | 结果/原因摘要 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| S1 | 男声歌唱 → 女声目标 | `Ok` (200) | `+11` | `0.75` | `0.15` | `0.50` | `130.06` / `240.0` | `198` (`1.98`) | `-9.13` / `-56.90` | `36.76` | `true` | 通过（`sim=587.3 ms`） |
| S2 | 女声歌唱 → 男声目标 | `Ok` (200) | `-12` | `0.75` | `0.15` | `0.75` | `244.96` / `115.0` | `200` (`2.00`) | `-10.20` / `-56.71` | `39.66` | `true` | 通过（`sim=587.5 ms`） |
| S3 | 同音域宽动态歌唱 | `Ok` (200) | `0` | `0.75` | `0.15` | `0.00` | `225.04` / `228.0` | `200` (`2.00`) | `-10.81` / `-56.66` | `27.54` | `true` | 通过（`sim=589.0 ms`） |
| S4 | 模拟男性干声说话 → 女声 | `Ok` (200) | `+8` | `0.75` | `0.15` | `0.00` | `142.02` / `228.0` | `230` (`2.30`) | `-9.41` / `-56.65` | `36.89` | `true` | 通过（`sim=602.0 ms`） |
| S5 | 模拟女性干声说话 → 男声 | `Ok` (200) | `-10` | `0.75` | `0.15` | `0.00` | `219.98` / `120.0` | `237` (`2.37`) | `-10.79` / `-56.70` | `38.84` | `true` | 通过（`sim=604.3 ms`） |
| S6 | 无 `.index` 回退 | `Ok` (200) | `+11` | `0.00` | `0.33` | `0.50` | `130.06` / `240.0` | `198` (`1.98`) | `-9.13` / `-56.90` | `36.76` | `false` | `index_rate=0, protect=0.33`（`200.9 ms`） |
| S7 | 缺失 `sculptor.json` | `NotReady` (409) | — | — | — | — | — | — | — | — | — | `sculptor.json missing`（`data=null`） |
| S8 | 非法 `sculptor.json` | `NotReady` (409) | — | — | — | — | — | — | — | — | — | `sculptor.json malformed: gender must be +1 or -1`（`data=null`） |
| S9 | 有效人声不足 (`< 0.50 s`) | `InvalidArgument` (400) | — | — | — | — | `181.38` / `240.0` | `24` (`0.24`) | `-10.48` / `-56.84` | `37.81` | `true` | `insufficient voiced speech (24 frames / 0.24s < 0.50 s)`（`data=null`） |
| S10 | 低信噪比输入 | `InvalidArgument` (400) | — | — | — | — | `150.01` / `240.0` | `192` (`1.92`) | `-7.05` / `-25.41` | `6.75` | `true` | `low SNR (6.75 dB < 10.0 dB, noise_floor=-25.41 dBFS)`（`data=null`） |
| S11a | 纯静音输入 | `InvalidArgument` (400) | — | — | — | — | — | — | `-54.71` / `-66.71` (max) | — | — | `input audio is silent or too quiet`（`data=null`） |
| S11b | 削波失真输入 | `InvalidArgument` (400) | — | — | — | — | — | — | `0.00` (`clip_ratio=0.1550`) | — | — | `input audio is clipping`（`data=null`） |
| S12a | 强齿音歌唱 + 远距离索引 | `Ok` (200) | `+9` | `0.75` | `0.15` | `0.00` | `145.09` / `240.0` | `196` (`1.96`) | `-9.28` / `-56.38` | `37.18` | `true` | `unvoiced_consonant=91`, `protect <= 0.15`（`618.6 ms`） |
| S12b | 宽动态 + `-38 dBFS` 底噪 | `Ok` (200) | `+5` | `0.75` | `0.33` | `0.50` | `179.84` / `240.0` | `148` (`1.48`) | `-1.83` / `-38.76` | `15.88` | `true` | `rms_mix_rate=0.50 > 0` 抑制底噪抬升（`560.7 ms`） |
| S13 | 非 320 样本整数倍输入 (`48100`) | `InvalidArgument` (400) | — | — | — | — | — | — | — | — | — | `input length 48100 is not a multiple of 320 samples`（`data=null`） |
| S14 | `sculptor.json` 浮点字段含布尔值 | `NotReady` (409) | — | — | — | — | — | — | — | — | — | `sculptor.json malformed: target_f0 must be a JSON number`（`data=null`） |
| S15 | 4% 数字静音缺口 + 低信噪比输入 | `InvalidArgument` (400) | — | — | — | — | `150.01` / `240.0` | `192` (`1.92`) | `-7.05` / `-25.32` | `6.65` | `true` | 排除 `-240 dBFS` 缺口后准确拒绝：`low SNR`（`data=null`） |
| S16 | `-35 dBFS` 稳态底噪 (`SNR=12.0 dB`) | `Ok` (200) | `+8` | `0.75` | `0.00` | `0.50` | `150.08` / `240.0` | `195` (`1.95`) | `-12.04` / `-35.25` | `12.00` | `true` | 自适应 `G_quiet` 命中停顿，推高 `rms_mix_rate=0.50`（`600.2 ms`） |
| S17a | `voiced_ratio > 0.90` 零停顿干净清唱 | `Ok` (200) | `+8` | `0.50` | `0.33` | `0.00` | `150.19` / `240.0` | `298` (`2.98`) | `-16.86` / `-25.90` | `0.16` | `true` | `voiced_cmndf_med <= 0.08` 且 `noise_floor <= -25` 放行零停顿清唱（`250.2 ms`） |
| S17b | `voiced_ratio > 0.90` 连续语音 + 强稳态噪 | `InvalidArgument` (400) | — | — | — | — | `150.17` / `240.0` | `295` (`2.95`) | `-9.34` / `-21.86` | `0.47` | `true` | `noise_floor > -40 dBFS` 且高周期误差，拒绝 `low SNR`（`data=null`） |
| S18 | 5% 1-LSB (`-90.3 dBFS`) 抖动缺口 + 低 SNR | `InvalidArgument` (400) | — | — | — | — | `150.01` / `240.0` | `192` (`1.92`) | `-7.05` / `-26.00` | `7.34` | `true` | 缺口悬崖守卫拦截 1-LSB 缺口不塌陷，拒绝 `low SNR`（`data=null`） |
| S19 | `-24 dBFS` 稳态噪底 (`SNR=10.06 dB`) | `Ok` (200) | `+8` | `0.75` | `0.15` | `0.75` | `150.09` / `240.0` | `194` (`1.94`) | `-2.51` / `-24.26` | `10.06` | `true` | 移除 `< 0.05` 硬上限后 `G_quiet` 命中，选出 `rms_mix_rate=0.75`（`613.5 ms`） |
| S20 | 24-bit 轻声 + `-105 dBFS` 停顿底噪 | `Ok` (200) | `+8` | `0.75` | `0.00` | `0.00` | `150.07` / `240.0` | `196` (`1.96`) | `-35.67` / `-105.17` | `60.03` | `true` | `>-120 dBFS` 保留真实 24-bit `-105 dBFS` 静音底噪（`593.5 ms`） |
| S21 | `10 Hz` 次声轰鸣 (`-20.1 dBFS`) + 连续人声 | `InvalidArgument` (400) | — | — | — | — | `150.19` / `240.0` | `298` (`2.98`) | `-11.00` / `-22.88` | `2.92` | `true` | `noise_floor > -25 dBFS` 拦截 `10 Hz` 次声绕过，拒绝 `low SNR`（`data=null`） |

## 3. 真实干声 WAV 与真实 FAISS `.index` 评估结果

使用脱敏后的外部真实资产夹具进行交叉评估：
- 音频夹具：`real-male-speech-10s`（44.1 kHz 双声道转 16 kHz 单声道）、`real-female-speech-10s`（48 kHz 双声道转 16 kHz 单声道）。
- 索引夹具：`IVF404_jotaro_v2.index`（`d=768, nlist=404, ntotal=15792`）、`IVF420_RinTohsaka_v2.index`（`d=768, nlist=420, ntotal=16410`）、`RezeCSM40k.index`（`d=768, nlist=504, ntotal=19668`）。

| 测试编号 | 音频切片 | 索引 & Sculptor 配置 | 返回码 (HTTP) | `pitch_shift` | `index_rate` | `protect` | `rms_mix_rate` | `user_f0` / `target_f0` (Hz) | `voiced_frames` (`s`) | `peak` / `noise` (dBFS) | `snr_db` | `has_index` | 备注 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| R1 | `real-male-speech-10s` `[0..3s]` | `IVF404_jotaro_v2.index`, `target=228, g=+1` | `Ok` (200) | `+4` | `0.50` | `0.00` | `0.00` | `185.07` / `228.0` | `158` (`1.58`) | `-2.39` / `-49.59` | `26.33` | `true` | `matched=150/150`, `sim=699.4 ms` |
| R2 | `real-male-speech-10s` `[6..9s]` | `IVF404_jotaro_v2.index`, `target=228, g=+1` | `Ok` (200) | `+4` | `0.50` | `0.00` | `0.25` | `181.07` / `228.0` | `160` (`1.60`) | `-5.67` / `-76.25` | `52.67` | `true` | `matched=150/150`, `sim=680.2 ms` |
| R3 | `real-male-speech-10s` `[0..3s]` | `IVF420_RinTohsaka_v2.index`, `target=228, g=+1` | `Ok` (200) | `+4` | `0.50` | `0.00` | `0.00` | `185.07` / `228.0` | `158` (`1.58`) | `-2.39` / `-49.59` | `26.33` | `true` | `matched=150/150`, `sim=694.2 ms` |
| R4 | `real-male-speech-10s` `[0..3s]` | `--no-index`, `target=228, g=+1` | `Ok` (200) | `+4` | `0.00` | `0.33` | `0.00` | `185.07` / `228.0` | `158` (`1.58`) | `-2.39` / `-49.59` | `26.33` | `false` | 无索引回退（`sim=238.7 ms`） |
| R5 | `real-male-speech-10s` `[0..3s]` + `5 dB` 白噪 | `IVF404_jotaro_v2.index`, `target=228, g=+1` | `InvalidArgument` (400) | — | — | — | — | `215.72` / `228.0` | `59` (`0.59`) | `-2.02` / `-27.53` | `9.80` | `true` | 拒绝：`low SNR (9.80 dB < 10.0 dB)` |
| R6 | `real-female-speech-10s` `[0..3s]` | `RezeCSM40k.index`, `target=120, g=-1` | `Ok` (200) | `+5` | `0.50` | `0.33` | `0.00` | `87.98` / `120.0` | `95` (`0.95`) | `-9.29` / `-60.67` | `29.67` | `true` | 剔除前导数字静音后恢复真实底噪；前 `2 s` 无声导致 F0 偏低 |
| R7 | `real-female-speech-10s` `[3..6s]` | `RezeCSM40k.index`, `target=120, g=-1` | `Ok` (200) | `-6` | `0.50` | `0.00` | `0.00` | `173.09` / `120.0` | `188` (`1.88`) | `-7.73` / `-95.04` | `77.98` | `true` | 有效语音段，降调 `-6` 半音（`sim=693.9 ms`） |
| R8 | `real-female-speech-10s` `[3..6s]` | `RezeCSM40k.index`, `target=240, g=+1` | `Ok` (200) | `+6` | `0.50` | `0.15` | `0.25` | `173.09` / `240.0` | `188` (`1.88`) | `-7.73` / `-95.04` | `77.98` | `true` | 同音频升调 `+6` 半音（`sim=697.2 ms`） |
| R9 | `real-female-speech-10s` `[3..6s]` | `--no-index`, `target=120, g=-1` | `Ok` (200) | `-6` | `0.00` | `0.33` | `0.00` | `173.09` / `120.0` | `188` (`1.88`) | `-7.73` / `-95.04` | `77.98` | `false` | 无索引回退（`sim=246.1 ms`） |
| R10 | `real-female-speech-10s` `[3..6s]` | `RezeCSM40k.index`, 缺失 `sculptor.json` | `NotReady` (409) | — | — | — | — | — | — | — | — | — | 拒绝：`sculptor.json missing` |

## 4. 候选网格扫描明细（`index_rate` / `protect` / `rms_mix_rate`）

### 4.1 Step 2：`index_rate` 膝点目标明细

目标最大化 $J_{\text{index}}(r) = \hat{G}(r) - 2.5 (1 - C(r)) - 0.20 r^2$，且要求安全门 $C(r^*) \ge 0.70$：

| 夹具 / 场景 | `r=0.00` ($C / \bar{d} / J$) | `r=0.25` ($C / \bar{d} / J$) | `r=0.50` ($C / \bar{d} / J$) | `r=0.75` ($C / \bar{d} / J$) | `r=1.00` ($C / \bar{d} / J$) | 最优 `r*` |
|---|---|---|---|---|---|---|
| `S1`（男→女合成歌唱） | `1.0000 / 4.1238 / 0.0000` | `0.9893 / 3.1001 / 0.2349` | `0.9552 / 2.0825 / 0.3847` | **`0.8986 / 1.0881 / 0.4470`** | `0.8252 / 0.3892 / 0.3629` | **`0.75`** |
| `S12a`（强齿音歌唱） | `1.0000 / 4.9058 / 0.0000` | `0.9851 / 3.6893 / 0.2197` | `0.9368 / 2.4778 / 0.3297` | **`0.8567 / 1.2858 / 0.3309`** | `0.7556 / 0.3899 / 0.1890` | **`0.75`** |
| `R1`（`real-male-speech-10s` + `IVF404_jotaro_v2.index`） | `1.0000 / 7.8055 / 0.0000` | `0.9889 / 5.8666 / 0.2251` | **`0.9100 / 3.9332 / 0.2548`** | `0.5770 / 2.0209 / -0.3786` | `-0.0374 / 0.4965 / -1.7935` | **`0.50`** |
| `R7`（`real-female-speech-10s` + `RezeCSM40k.index`） | `1.0000 / 7.7789 / 0.0000` | `0.9886 / 5.8464 / 0.2218` | **`0.9085 / 3.9177 / 0.2465`** | `0.5804 / 2.0041 / -0.3759` | `-0.0178 / 0.4278 / -1.7445` | **`0.50`** |

### 4.2 Step 3：`protect` 辅音保护扫频明细

遵循实时路径极性（`0.0` = 100% 保护，`0.50` = 0% 保护），最小化 $J_{\text{protect}}(p) = 0.50 \hat{L}_{\text{harm}} + 0.35 \hat{E}_{\text{HF}} + 0.15 \hat{\Delta}_{\text{seam}}$：

| 夹具 / 场景 | `p=0.00` ($L_{\text{harm}} / E_{\text{HF}} / \Delta / J$) | `p=0.15` ($L_{\text{harm}} / E_{\text{HF}} / \Delta / J$) | `p=0.33` ($L_{\text{harm}} / E_{\text{HF}} / \Delta / J$) | `p=0.50` ($L_{\text{harm}} / E_{\text{HF}} / \Delta / J$) | 最优 `p*` |
|---|---|---|---|---|---|
| `S1`（`40` 辅音帧） | `0.1486 / 0.9954 / 5.1734 / 0.2859` | **`0.1736 / 1.0244 / 4.4810 / 0.2815`** | `0.2535 / 1.0740 / 3.6602 / 0.3055` | `0.8833 / 6.7335 / 0.9383 / 0.8772` | **`0.15`** |
| `S12a`（`91` 强齿音帧） | `0.1163 / 0.2702 / 5.1499 / 0.2305` | **`0.1245 / 0.2860 / 4.4470 / 0.2155`** | `0.1746 / 0.4370 / 3.6155 / 0.2278` | `0.8796 / 6.5870 / 0.8889 / 0.8759` | **`0.15`** |
| `R1`（`103` 无声辅音帧） | **`0.4296 / 1.1558 / 4.1277 / 0.5478`** | `0.4802 / 1.1219 / 3.5641 / 0.5537` | `0.5935 / 1.1884 / 2.8961 / 0.6057` | `0.8301 / 2.9096 / 0.7030 / 0.8755` | **`0.00`** |
| `R7`（`68` 无声辅音帧） | **`0.4061 / 1.4983 / 4.1709 / 0.5869`** | `0.4319 / 1.5160 / 3.6106 / 0.5870` | `0.4800 / 1.6572 / 2.9469 / 0.6113` | `0.6993 / 3.5783 / 0.7561 / 0.8772` | **`0.00`** |
| `R8`（同音频升调 `+6`） | `0.4067 / 1.3600 / 4.1709 / 0.5489` | **`0.4362 / 1.3214 / 3.6106 / 0.5434`** | `0.5155 / 1.4735 / 2.9469 / 0.5856` | `0.7880 / 3.3801 / 0.7561 / 0.8772` | **`0.15`** |

### 4.3 Step 4：`rms_mix_rate` 扫频明细

极性遵循实时路径（`0.0` = 100% 跟随输入 RMS，`1.0` = 0% 跟随），最小化 $J_{\text{rms}}(m) = 1.0 E_{\text{env}} + w_{\text{noise}} B_{\text{noise}} + 100.0 P_{\text{clip}}$（其中 `noise_floor_dbfs > -42.0 dBFS` 时 $w_{\text{noise}} = 1.2$，其余干净场景 $w_{\text{noise}} = 0.8$）：

| 夹具 / 场景 | `m=0.00` ($E_{\text{env}} / B_{\text{noise}} / J$) | `m=0.25` ($E_{\text{env}} / B_{\text{noise}} / J$) | `m=0.50` ($E_{\text{env}} / B_{\text{noise}} / J$) | `m=0.75` ($E_{\text{env}} / B_{\text{noise}} / J$) | `m=1.00` ($E_{\text{env}} / B_{\text{noise}} / J$) | 最优 `m*` |
|---|---|---|---|---|---|---|
| `S1` | `0.3983 / 4.3299 / 3.8622` | `0.7433 / 3.4707 / 3.5199` | **`1.2481 / 2.5562 / 3.2931`** | `1.7430 / 2.0349 / 3.3709` | `2.2260 / 1.7282 / 3.6086` | **`0.50`** |
| `S3` | **`0.9299 / 3.4649 / 3.7018`** | `1.2648 / 3.1151 / 3.7569` | `1.9587 / 2.1934 / 3.7134` | `2.6701 / 1.6497 / 3.9899` | `3.3701 / 1.2220 / 4.3477` | **`0.00`** |
| `S12b`（`-38 dBFS` 底噪） | `7.5064 / 7.7948 / 16.8601` | `7.5490 / 5.3068 / 13.9172` | **`9.5499 / 2.6558 / 12.7368`** | `14.3222 / 0.0832 / 14.4221` | `19.0901 / 0.0000 / 19.0901` | **`0.50`** |
| `S16`（`-35 dBFS` 稳态噪） | `0.1366 / 4.9630 / 6.0923` | `2.0772 / 2.9573 / 5.6259` | **`4.1659 / 0.9614 / 5.3196`** | `6.2554 / 0.0000 / 6.2554` | `8.3446 / 0.0000 / 8.3446` | **`0.50`** |
| `S19`（`-24 dBFS` 稳态噪） | `0.1615 / 6.3898 / 7.8292` | `2.0024 / 4.0334 / 6.8425` | `4.0136 / 1.6795 / 6.0290` | **`6.0249 / 0.0000 / 6.0249`** | `8.0347 / 0.0000 / 8.0347` | **`0.75`** |
| `R1`（`real-male-speech-10s` `[0..3s]`） | **`5.5948 / 1.9128 / 7.1250`** | `6.1113 / 1.4247 / 7.2510` | `8.4344 / 0.6454 / 8.9507` | `12.4393 / 0.0186 / 12.4542` | `16.4330 / 0.0000 / 16.4330` | **`0.00`** |
| `R2`（`real-male-speech-10s` `[6..9s]`） | `4.4632 / 2.5302 / 6.4874` | **`5.0302 / 1.5905 / 6.3026`** | `7.4137 / 0.6871 / 7.9634` | `10.8811 / 0.3752 / 11.1813` | `14.3698 / 0.5964 / 14.8470` | **`0.25`** |
| `R8`（`real-female-speech-10s` `[3..6s]`） | `8.8118 / 8.0061 / 15.2167` | **`9.0092 / 7.5698 / 15.0650`** | `10.6973 / 7.9330 / 17.0437` | `15.1004 / 9.0917 / 22.3737` | `19.7798 / 10.7498 / 28.3797` | **`0.25`** |

## 5. 关键算法洞察与阈值定标结论（与 `SPEC-03` 1:1 对齐）

1. **数字静音排除、悬崖守卫与密辅音 SNR 门控交互**：
   - 计算底噪分位（`p3` / `p5` / `p10`）与 `unvoiced_e` 前必须先过滤 `frame_e_db > -120.0`：既排除 `-240.0 dBFS` 近似数字零帧（如 `S15` 与 `R6`），又同时保留 `R7`/`R8` 中 `-95 dBFS`（16-bit）与 `S20` 中 `-105 dBFS`（24-bit）的真实轻声停顿。
   - 缺口悬崖守卫仅在 `(p10_e - p3_e) > 6.0 and not (p3_e < -80.0 and p10_e > -55.0)` 时切换至 `p3`：既在密齿音/连唱停顿 `< 10%` 场景（如 `S12a`）恢复真实 `-56.38 dBFS` 底噪，又拦截 `S18` 中 `5%` 1-LSB（`-90.3 dBFS`）抖动缺口拉塌 `-26 dBFS` 高噪底（而在平稳噪声 `R5`、`S15` 下维持无偏 `p10` 估计）。
   - 当极低 SNR（如 `< 4 dB`）环境噪声压垮 YIN 周期性导致 `voiced_frames < 50` 时，若 `noise_floor_dbfs > -45.0 dBFS` 且 `snr_db < 10.0 dB`，优先返回 `low SNR` 而非 `insufficient voiced speech`。
2. **输入帧对齐、错误信封与连续清唱 `10 Hz` 次声守卫**：
   - 生产端与仿真器均强制 `len(audio_16k) % 320 == 0`（对齐 `pre` -> `rvc-in.sock` `InputFrame` 320 样本契约），否则返回 `InvalidArgument`（400）。
   - `SculptorParams` 解析拒绝 JSON 布尔值混入 `target_f0` / `target_f0_std` / `softness`（对齐 C++ `nlohmann::json::get<float>()`）。错误响应严格对齐 `core/src/ctl/schema.rs` 与 `SPEC-03`/`SPEC-04`/`SPEC-06` 线协议契约，**`data` 恒为 `None`（`null`）**，仿真器内部调试指标置于独立 `sim_diagnostics` 字段。
   - 对于 `voiced_ratio > 0.90` 的连续无停顿片段，仅当 `noise_floor_dbfs <= -40.0 dBFS` 或（`voiced_cmndf_med <= 0.08` 且 `noise_floor_dbfs <= -25.0 dBFS`）时才放宽 `< 10 dB` SNR 门槛；既放行干净零停顿清唱（`S17a`），又阻断高噪连续语音（`S17b`）与绕过 `48 Hz` 高通滤波器的 `10 Hz` 次声轰鸣（`S21`，`-20.1 dBFS`）。
3. **YIN 基频阈值与倍频/半频抑制**：
   - 早期 YIN 阈值 `max(0.22, ...)` 在干净人声（`global_min ≈ 0.03`）上会误触二倍频极小值，改为标准 YIN `0.15` 绝对门限后干净切片 F0 稳定；同时真实女声样本 `real-female-speech-10s` 前 `2.0 s` 几乎静音导致 `[0..3s]` 切片 `user_median_f0_hz` 落至 `87.98 Hz`，提示生产端引导用户“在按下试音后持续出声 3 s”可避免前导静音拉偏基频中位数。
4. **C++ `apply_realtime_rms_mix_and_limit` 底噪门与无上限自适应 `G_quiet`**：
   - `rvc/src/rvc/inferencer.cpp:588` 的门限位于 `in_rms < 0.005`（约 `-46 dBFS`），对于 `-38 dBFS` 至 `-24 dBFS`（`0.012..0.063`）的稳态底噪不会触发门限。固定阈值 `in_rms < 0.015`（`-36.5 dBFS`）与 `< 0.05`（`-26.02 dBFS`）硬上限都会在较高噪底上使 `G_quiet` 为空。移除 `< 0.05` 硬上限后采用 `in_rms < 0.015` 或（`in_rms_db <= max(-36.5, noise_floor_dbfs + 6.0)` 且无有声帧），并在 `noise_floor_dbfs > -42.0 dBFS` 时将 `w_noise` 从 `0.8` 提至 `1.2`，可在 `S12b`、`S16` 与 `-24 dBFS` 的 `S19` 上稳定选中 `rms_mix_rate > 0`（`0.50` / `0.75`）抑制底噪抬升，同时保持 `S1`/`S3`/`R1`/`R2`/`R8` 等干净场景表现不变。
   - `limit_peak`（`rvc/src/rvc/inferencer.cpp:235-242`）是全局等比缩放而非硬削波，峰值过载后仅单样本达到 `0.99`；校准评估必须在 `limit_peak` **之前**统计 `|y_pre| >= 0.989` 比例 `P_clip`。
5. **C++ `infer_window` 与 `infer_realtime` 的 `protect == 0.0` 语义差异**：
   - `rvc/src/rvc/inferencer.cpp:1304` 离线窗路径存在 `params.protect == 0.0f` 跳过混合的分支，与 `apply_realtime_protect`（`0.0` = 100% 保护、`0.5` = 0% 保护）相反；生产端 `RVC_CALIBRATE` 必须复用 `apply_realtime_protect` 极性。
6. **Jetson Orin Nano Super 8 GB 算力与超时预算**：
   - 依据 `reports/sculptor-golden-parity-20261128/RESULTS.md` FP16 TensorRT 实测口径（`hubert-realtime 9.73 ms`、`rmvpe-realtime 4.92 ms`、`front 4.72 ms`、`decoder 5.18 ms`、`IndexSearch ~6 ms`），采用“单次特征提取 + 单次 `r=1.0` `IndexSearch` 缓存”后：RMVPE（~`49 ms`）+ HuBERT（~`10 ms`）+ `IndexSearch`（`6..37 ms`）+ Step 2/3 共 `8–9` 次 Generator 合成（~`456–513 ms`）+ Step 4 纯 CPU RMS（~`8 ms`），`RVC_CALIBRATE` 推理总耗时约 **0.62–0.65 s**（动态 ONNX 回退约 **1.6–2.0 s**）。叠加 `3.0 s` 干声采集与 `~0.3 s` 流停/恢复，端到端 `DAEMON_RVC_CALIBRATE` 墙钟约 **4.0–5.3 s**，可稳妥落入 `15,000 ms` 内部超时与 `>= 20,000 ms` 控制面总预算内。

## 6. 5.0 s 口径补充复测（2026-12-04）

按用户确认将生产采集时长由 `3.0 s`（`150` 帧 / `4,000 ms` 截止）调整为 **`5.0 s`（`250` 帧 / `80,000` 样本 / `6,000 ms` 截止）**，前端改为自然说几句话或唱几句（不强制固定试音句）。同步调整 `tools/simulate_rvc_calibrate.py` 默认时长后重跑全套确定性回归：

- `python3 tools/simulate_rvc_calibrate.py`：`21/21` 全部通过（`Suite status: ALL PASSED`，退出码 `0`）；其中 `S13` 非对齐长度断言同步覆盖 `80,100` 样本，`S1..S21` 门控与参数选择保持稳定。
- Jetson Orin Nano Super 8 GB 预算相应缩放：`5.0 s` 干声 FP16 TRT 推理耗时约 **`0.95–1.10 s`**（动态 ONNX 回退约 **`2.5–3.2 s`**），叠加 `5.0 s` 采音与 `~0.3 s` 流停/恢复，墙钟约 **`6.3–8.5 s`**，仍远低于 `15,000 ms` 内部超时与 `>= 20,000 ms` 控制面总预算。

## 适用范围

- 本报告量化数据基于宿主机离线仿真器 `tools/simulate_rvc_calibrate.py`（声源-滤波器合成声码器 + 768 维正交投影替代真实 TensorRT HuBERT/NSF-HiFiGAN 权重），结合真实干声 WAV 与真实 FAISS `IndexIVFFlat`（`.index`）资产执行。
- 涉及 `core/include/mozart/ctl.h`、`web-adapter/src/error.rs` 及 `rvc/src/rvc/{index_search,feature_extractor,inferencer,sculptor,model_loader}.cpp` 的错误码与 DSP 公式均核对至当前 `feat/rvc-calibrate` 基线源码；真实板端 TensorRT 声码器数值分布与端到端采集延迟需在后续 M2 规格落地并部署 Jetson Orin Nano 后补充实机回录验证。
