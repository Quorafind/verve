//! ISO BMFF 编解码配置解析与负载转换辅助模块：
//! - H.264 (`avcC`) / HEVC (`hvcC`) 参数集解析与 AVCC/HVCC → Annex-B 转换；
//! - AAC (`esds` → `AudioSpecificConfig` → 12 字节 `HEAACWAVEINFO` + ASC)；
//! - Opus (`dOps` → RFC 7845 `OpusHead`)。

use std::sync::Arc;

use super::types::{AudioCodec, ParseError, VideoCodec};

const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// AAC `AudioSpecificConfig` 采样率索引查表（ISO 14496-3 Table 1.18）。
const AAC_SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// 解析 ISO 14496-15 `avcC` 负载为 H.264 配置与 Annex-B 序列头。
pub(crate) fn parse_avcc(data: &[u8]) -> Result<VideoCodec, ParseError> {
    if data.len() < 7 {
        return Err(ParseError("avcC 数据过短".into()));
    }
    let nal_length_size = (data[4] & 0x03) + 1;
    let num_sps = usize::from(data[5] & 0x1F);
    let mut pos = 6usize;
    let mut sps = Vec::with_capacity(num_sps);
    for _ in 0..num_sps {
        let len = read_u16_at(data, &mut pos, "avcC SPS 长度越界")?;
        let nal = read_slice_at(data, &mut pos, usize::from(len), "avcC SPS 负载越界")?;
        sps.push(nal.to_vec());
    }
    let num_pps = usize::from(read_u8_at(data, &mut pos, "avcC 缺少 PPS 计数")?);
    let mut pps = Vec::with_capacity(num_pps);
    for _ in 0..num_pps {
        let len = read_u16_at(data, &mut pos, "avcC PPS 长度越界")?;
        let nal = read_slice_at(data, &mut pos, usize::from(len), "avcC PPS 负载越界")?;
        pps.push(nal.to_vec());
    }
    let annex_b_header = build_annex_b_header(&[&sps, &pps]);
    Ok(VideoCodec::H264 {
        nal_length_size,
        sps,
        pps,
        annex_b_header,
    })
}

/// 解析 ISO 14496-15 `hvcC` 负载为 HEVC 配置与 Annex-B 序列头。
pub(crate) fn parse_hvcc(data: &[u8]) -> Result<VideoCodec, ParseError> {
    if data.len() < 23 {
        return Err(ParseError("hvcC 数据过短".into()));
    }
    let nal_length_size = (data[21] & 0x03) + 1;
    let num_arrays = usize::from(data[22]);
    let mut pos = 23usize;
    let (mut vps, mut sps, mut pps) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..num_arrays {
        let header = read_u8_at(data, &mut pos, "hvcC array 头越界")?;
        let nal_type = header & 0x3F;
        let count = usize::from(read_u16_at(data, &mut pos, "hvcC array NALU 数量越界")?);
        for _ in 0..count {
            let len = read_u16_at(data, &mut pos, "hvcC NALU 长度越界")?;
            let nal = read_slice_at(data, &mut pos, usize::from(len), "hvcC NALU 负载越界")?;
            match nal_type {
                32 => vps.push(nal.to_vec()),
                33 => sps.push(nal.to_vec()),
                34 => pps.push(nal.to_vec()),
                _ => {}
            }
        }
    }
    let annex_b_header = build_annex_b_header(&[&vps, &sps, &pps]);
    Ok(VideoCodec::Hevc {
        nal_length_size,
        vps,
        sps,
        pps,
        annex_b_header,
    })
}

fn build_annex_b_header(groups: &[&[Vec<u8>]]) -> Arc<[u8]> {
    let total: usize = groups
        .iter()
        .flat_map(|g| g.iter())
        .map(|nal| 4 + nal.len())
        .sum();
    let mut out = Vec::with_capacity(total);
    for group in groups {
        for nal in *group {
            out.extend_from_slice(&ANNEX_B_START_CODE);
            out.extend_from_slice(nal);
        }
    }
    Arc::from(out)
}

/// 将 AVCC/HVCC 长度前缀样本转换为 Annex-B 字节流，并在关键帧头按需前置参数集。
/// 返回 `(转换后字节, 样本内是否包含 IDR/IRAP 关键帧 NALU)`。
pub(crate) fn avcc_to_annex_b(
    sample: &[u8],
    nal_length_size: u8,
    annex_b_header: &[u8],
    is_hevc: bool,
    hint_keyframe: bool,
) -> Result<(Vec<u8>, bool), ParseError> {
    let len_bytes = usize::from(nal_length_size);
    if !matches!(len_bytes, 1 | 2 | 4) {
        return Err(ParseError(format!(
            "不支持的 NAL 长度字段字节数: {len_bytes}"
        )));
    }
    let mut pos = 0usize;
    let mut nals: Vec<&[u8]> = Vec::new();
    let mut has_idr = false;
    let mut has_sps = false;
    while pos < sample.len() {
        if pos + len_bytes > sample.len() {
            return Err(ParseError("AVCC/HVCC NALU 长度前缀截断".into()));
        }
        let nal_len = match len_bytes {
            1 => usize::from(sample[pos]),
            2 => usize::from(u16::from_be_bytes([sample[pos], sample[pos + 1]])),
            _ => u32::from_be_bytes([
                sample[pos],
                sample[pos + 1],
                sample[pos + 2],
                sample[pos + 3],
            ]) as usize,
        };
        pos += len_bytes;
        if nal_len == 0 {
            continue;
        }
        let end = pos
            .checked_add(nal_len)
            .filter(|&e| e <= sample.len())
            .ok_or_else(|| ParseError("AVCC/HVCC NALU 负载越界".into()))?;
        let nal = &sample[pos..end];
        pos = end;
        if is_hevc {
            if nal.len() >= 2 {
                let nal_type = (nal[0] >> 1) & 0x3F;
                if (16..=21).contains(&nal_type) {
                    has_idr = true;
                }
                if nal_type == 33 {
                    has_sps = true;
                }
            }
        } else if let Some(&first) = nal.first() {
            let nal_type = first & 0x1F;
            if nal_type == 5 {
                has_idr = true;
            }
            if nal_type == 7 {
                has_sps = true;
            }
        }
        nals.push(nal);
    }

    let is_key = hint_keyframe || has_idr;
    let prepend_header = is_key && !has_sps && !annex_b_header.is_empty();
    let cap = nals.iter().map(|n| 4 + n.len()).sum::<usize>()
        + if prepend_header {
            annex_b_header.len()
        } else {
            0
        };
    let mut out = Vec::with_capacity(cap);
    if prepend_header {
        out.extend_from_slice(annex_b_header);
    }
    for nal in nals {
        out.extend_from_slice(&ANNEX_B_START_CODE);
        out.extend_from_slice(nal);
    }
    Ok((out, is_key))
}

/// 解析 ISO 14496-1 `esds`（FullBox 负载，包含前 4 字节 version/flags），
/// 返回 `(AudioCodec::Aac, 可选修正采样率, 可选修正声道数)`。
pub(crate) fn parse_esds(
    full_box_payload: &[u8],
) -> Result<(AudioCodec, Option<u32>, Option<u16>), ParseError> {
    if full_box_payload.len() < 4 {
        return Err(ParseError("esds 负载过短".into()));
    }
    let asc = extract_asc_from_descriptors(&full_box_payload[4..])
        .ok_or_else(|| ParseError("esds 中未找到 AudioSpecificConfig (tag 0x05)".into()))?;
    let (sr, ch) = parse_asc_audio_params(&asc);
    let user_data = build_heaac_waveinfo_user_data(&asc);
    Ok((
        AudioCodec::Aac {
            audio_specific_config: Arc::from(asc),
            heaac_waveinfo_user_data: user_data,
        },
        sr,
        ch,
    ))
}

/// 递归扫描 ISO 14496-1 Descriptor 树提取 tag `0x05`（`DecSpecificInfoTag`）。
fn extract_asc_from_descriptors(mut data: &[u8]) -> Option<Vec<u8>> {
    while !data.is_empty() {
        let tag = data[0];
        let (size, header_len) = read_descriptor_size(&data[1..])?;
        let start = 1 + header_len;
        let end = start.checked_add(size)?.min(data.len());
        let body = &data[start..end];
        data = &data[end..];
        match tag {
            0x05 => return Some(body.to_vec()),
            0x03 => {
                // ES_Descriptor: 2B ES_ID + 1B flags + 可选依赖/URL/OCR 字段
                if body.len() < 3 {
                    return None;
                }
                let flags = body[2];
                let mut pos = 3usize;
                if flags & 0x80 != 0 {
                    pos += 2;
                }
                if flags & 0x40 != 0 {
                    let url_len = usize::from(*body.get(pos)?);
                    pos += 1 + url_len;
                }
                if flags & 0x20 != 0 {
                    pos += 2;
                }
                if pos <= body.len()
                    && let Some(found) = extract_asc_from_descriptors(&body[pos..])
                {
                    return Some(found);
                }
            }
            0x04 => {
                // DecoderConfigDescriptor: 13 字节固定头后接子 descriptor
                if body.len() > 13
                    && let Some(found) = extract_asc_from_descriptors(&body[13..])
                {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn read_descriptor_size(data: &[u8]) -> Option<(usize, usize)> {
    let mut size = 0usize;
    for (idx, &byte) in data.iter().take(4).enumerate() {
        size = (size << 7) | usize::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            return Some((size, idx + 1));
        }
    }
    None
}

/// 从 `AudioSpecificConfig` 提取真实的采样率与声道数。
fn parse_asc_audio_params(asc: &[u8]) -> (Option<u32>, Option<u16>) {
    if asc.len() < 2 {
        return (None, None);
    }
    let freq_idx = ((asc[0] & 0x07) << 1) | ((asc[1] >> 7) & 0x01);
    let sample_rate = AAC_SAMPLE_RATES.get(usize::from(freq_idx)).copied();
    let ch_cfg = (asc[1] >> 3) & 0x0F;
    let channels = match ch_cfg {
        1..=6 => Some(u16::from(ch_cfg)),
        7 => Some(8),
        _ => None,
    };
    (sample_rate, channels)
}

/// 构造 Windows Media Foundation `MFAudioFormat_AAC`（Raw payload）要求的 `MF_MT_USER_DATA`：
/// 12 字节 `HEAACWAVEINFO`（小端）紧接原始 `AudioSpecificConfig`。
pub(crate) fn build_heaac_waveinfo_user_data(asc: &[u8]) -> Arc<[u8]> {
    let mut out = Vec::with_capacity(12 + asc.len());
    out.extend_from_slice(&0u16.to_le_bytes()); // wPayloadType = 0 (Raw AAC)
    out.extend_from_slice(&0x00FEu16.to_le_bytes()); // wAudioProfileLevelIndication = unspecified
    out.extend_from_slice(&0u16.to_le_bytes()); // wStructType = 0
    out.extend_from_slice(&0u16.to_le_bytes()); // wReserved1 = 0
    out.extend_from_slice(&0u32.to_le_bytes()); // dwReserved2 = 0
    out.extend_from_slice(asc);
    Arc::from(out)
}

/// 解析 ISO BMFF `dOps` 构造 RFC 7845 `OpusHead`（返回 `(AudioCodec::Opus, channels)`）。
pub(crate) fn parse_dops(data: &[u8]) -> Result<(AudioCodec, u16), ParseError> {
    if data.len() < 11 {
        return Err(ParseError("dOps 数据过短".into()));
    }
    let channels = data[1];
    let pre_skip = u16::from_be_bytes([data[2], data[3]]);
    let input_rate = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    let output_gain = i16::from_be_bytes([data[8], data[9]]);
    let mapping_family = data[10];
    let mut head = Vec::with_capacity(19 + data.len().saturating_sub(11));
    head.extend_from_slice(b"OpusHead");
    head.push(1); // RFC 7845 version
    head.push(channels);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&input_rate.to_le_bytes());
    head.extend_from_slice(&output_gain.to_le_bytes());
    head.push(mapping_family);
    if mapping_family != 0 && data.len() > 11 {
        head.extend_from_slice(&data[11..]);
    }
    Ok((
        AudioCodec::Opus {
            opus_head: Arc::from(head),
        },
        u16::from(channels),
    ))
}

fn read_u8_at(data: &[u8], pos: &mut usize, msg: &str) -> Result<u8, ParseError> {
    let val = *data.get(*pos).ok_or_else(|| ParseError(msg.into()))?;
    *pos += 1;
    Ok(val)
}

fn read_u16_at(data: &[u8], pos: &mut usize, msg: &str) -> Result<u16, ParseError> {
    let slice = read_slice_at(data, pos, 2, msg)?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_slice_at<'a>(
    data: &'a [u8],
    pos: &mut usize,
    len: usize,
    msg: &str,
) -> Result<&'a [u8], ParseError> {
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= data.len())
        .ok_or_else(|| ParseError(msg.into()))?;
    let slice = &data[*pos..end];
    *pos = end;
    Ok(slice)
}
