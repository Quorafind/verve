//! 纯 Rust 零依赖 ISO BMFF / fragmented MP4（fMP4）流式增量解封装器。
//!
//! 支持任意字节边界分片喂入、双轨分离与单轨复用、以及 ABR 清晰度切换新 `moov`。

use std::collections::HashMap;
use std::sync::Arc;

use super::codec_cfg::{avcc_to_annex_b, parse_avcc, parse_dops, parse_esds, parse_hvcc};
use super::types::{
    HNS_PER_SEC, ParseError, ParsedSegment, RawSample, SegmentParser, TrackCodec, TrackConfig,
    TrackKind, VideoCodec, hns_to_secs,
};

/// 单个顶层 Box 安全上限（256 MiB），防止恶意畸形流触发内存耗尽。
const MAX_BOX_SIZE: usize = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default)]
struct TrexDefaults {
    duration: u32,
    size: u32,
    flags: u32,
}

#[derive(Debug)]
struct PendingMoof {
    /// 整个 `moof` box 自身占用的字节数（含头部）。
    moof_size: usize,
    /// `moof` 结束与紧随 `mdat` 开始之间跳过的中间 box（如 `emsg`/`free`）总字节数。
    gap_bytes: usize,
    trafs: Vec<ParsedTraf>,
}

#[derive(Debug)]
struct ParsedTraf {
    track_id: u32,
    base_decode_time: Option<u64>,
    default_duration: Option<u32>,
    default_size: Option<u32>,
    default_flags: Option<u32>,
    truns: Vec<ParsedTrun>,
}

#[derive(Debug)]
struct ParsedTrun {
    data_offset: Option<i32>,
    first_sample_flags: Option<u32>,
    entries: Vec<TrunEntry>,
}

#[derive(Clone, Copy, Debug, Default)]
struct TrunEntry {
    duration: Option<u32>,
    size: Option<u32>,
    flags: Option<u32>,
    cto: i64,
}

/// 增量 ISO BMFF / fMP4 分段解析器。
#[derive(Default)]
pub struct Fmp4Parser {
    pending: Vec<u8>,
    tracks: HashMap<u32, TrackConfig>,
    running_dts: HashMap<u32, u64>,
    pending_moof: Option<PendingMoof>,
}

impl Fmp4Parser {
    pub fn new() -> Self {
        Self::default()
    }

    fn process_top_box(
        &mut self,
        box_type: [u8; 4],
        header_len: usize,
        total_len: usize,
        payload: &[u8],
    ) -> Result<Option<ParsedSegment>, ParseError> {
        match &box_type {
            b"ftyp" | b"styp" | b"sidx" | b"free" | b"skip" | b"emsg" | b"prft" | b"uuid"
            | b"meta" | b"pdin" => {
                if let Some(moof) = &mut self.pending_moof {
                    moof.gap_bytes = moof.gap_bytes.saturating_add(total_len);
                }
                Ok(None)
            }
            b"moov" => {
                self.pending_moof = None;
                let init = self.parse_moov(payload)?;
                Ok(Some(init))
            }
            b"moof" => {
                let trafs = parse_moof(payload)?;
                self.pending_moof = Some(PendingMoof {
                    moof_size: total_len,
                    gap_bytes: 0,
                    trafs,
                });
                Ok(None)
            }
            b"mdat" => {
                let Some(moof) = self.pending_moof.take() else {
                    return Err(ParseError("收到孤立的 mdat（缺少配对 moof）".into()));
                };
                let samples_by_track = self.extract_mdat(&moof, header_len, payload)?;
                Ok(Some(ParsedSegment::Media { samples_by_track }))
            }
            _ => {
                // 遇到未知顶层辅助 box 时安全跳过；若在 moof 与 mdat 之间则计入偏移。
                if let Some(moof) = &mut self.pending_moof {
                    moof.gap_bytes = moof.gap_bytes.saturating_add(total_len);
                }
                Ok(None)
            }
        }
    }

    fn parse_moov(&mut self, payload: &[u8]) -> Result<ParsedSegment, ParseError> {
        let children = iter_children(payload)?;
        let mut mvhd_timescale = 0u32;
        let mut mvhd_duration: Option<f64> = None;
        let mut mehd_duration_ticks: Option<u64> = None;
        let mut trex_map: HashMap<u32, TrexDefaults> = HashMap::new();
        let mut parsed_tracks: Vec<TrackConfig> = Vec::new();

        for (tag, body) in &children {
            match tag {
                b"mvhd" => {
                    let (ts, dur) = parse_mvhd(body)?;
                    mvhd_timescale = ts;
                    mvhd_duration = dur;
                }
                b"mvex" => parse_mvex(body, &mut mehd_duration_ticks, &mut trex_map)?,
                _ => {}
            }
        }
        for (tag, body) in &children {
            if tag == b"trak"
                && let Some(mut track) = parse_trak(body, mvhd_timescale)?
            {
                if let Some(trex) = trex_map.get(&track.track_id) {
                    track.default_sample_duration = trex.duration;
                    track.default_sample_size = trex.size;
                    track.default_sample_flags = trex.flags;
                }
                if let Some(prev) = self.tracks.get(&track.track_id) {
                    track.config_generation = if prev.format_changed(&track) {
                        prev.config_generation + 1
                    } else {
                        prev.config_generation
                    };
                }
                self.tracks.insert(track.track_id, track.clone());
                parsed_tracks.push(track);
            }
        }
        if parsed_tracks.is_empty() {
            return Err(ParseError("moov 中未解析出任何受支持的音视频轨".into()));
        }
        let duration_secs = mehd_duration_ticks
            .filter(|_| mvhd_timescale > 0)
            .map(|ticks| ticks as f64 / f64::from(mvhd_timescale))
            .or(mvhd_duration);
        Ok(ParsedSegment::Init {
            duration_secs,
            tracks: parsed_tracks,
        })
    }

    fn extract_mdat(
        &mut self,
        moof: &PendingMoof,
        mdat_header_len: usize,
        mdat_payload: &[u8],
    ) -> Result<Vec<(u32, Vec<RawSample>)>, ParseError> {
        let mdat_base_rel = moof
            .moof_size
            .saturating_add(moof.gap_bytes)
            .saturating_add(mdat_header_len) as isize;
        let mut results: Vec<(u32, Vec<RawSample>)> = Vec::with_capacity(moof.trafs.len());
        let mut fallback_cursor = 0usize;

        for traf in &moof.trafs {
            let Some(track) = self.tracks.get(&traf.track_id).cloned() else {
                continue;
            };
            let mut dts = traf
                .base_decode_time
                .unwrap_or_else(|| self.running_dts.get(&traf.track_id).copied().unwrap_or(0));
            let mut samples = Vec::new();
            for trun in &traf.truns {
                let mut offset = match trun.data_offset {
                    Some(rel) => {
                        let pos = (rel as isize) - mdat_base_rel;
                        if pos < 0 || (pos as usize) > mdat_payload.len() {
                            return Err(ParseError("trun data_offset 超出 mdat 范围".into()));
                        }
                        pos as usize
                    }
                    None => fallback_cursor,
                };
                extract_trun_samples(
                    &track,
                    traf,
                    trun,
                    mdat_payload,
                    &mut offset,
                    &mut dts,
                    &mut samples,
                )?;
                fallback_cursor = offset;
            }
            self.running_dts.insert(traf.track_id, dts);
            results.push((traf.track_id, samples));
        }
        Ok(results)
    }
}

impl SegmentParser for Fmp4Parser {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<ParsedSegment>, ParseError> {
        let mut buf = std::mem::take(&mut self.pending);
        buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut consumed = 0usize;
        let result = (|| -> Result<(), ParseError> {
            while consumed < buf.len() {
                let slice = &buf[consumed..];
                match read_box_header(slice)? {
                    BoxHeader::NeedMore => break,
                    BoxHeader::Ready {
                        box_type,
                        header_len,
                        total_len,
                    } => {
                        if slice.len() < total_len {
                            break;
                        }
                        let payload = &slice[header_len..total_len];
                        if let Some(seg) =
                            self.process_top_box(box_type, header_len, total_len, payload)?
                        {
                            out.push(seg);
                        }
                        consumed += total_len;
                    }
                }
            }
            Ok(())
        })();
        if consumed > 0 {
            buf.drain(..consumed);
            // 释放大块分片解析后的多余容量，避免高水位容量伴随整个播放周期。
            if buf.capacity() > 4 * 1024 * 1024 && buf.len() * 4 < buf.capacity() {
                buf.shrink_to_fit();
            }
        }
        self.pending = buf;
        result?;
        Ok(out)
    }

    fn reset(&mut self) {
        self.pending = Vec::new();
        self.pending_moof = None;
    }
}

fn extract_trun_samples(
    track: &TrackConfig,
    traf: &ParsedTraf,
    trun: &ParsedTrun,
    mdat: &[u8],
    offset: &mut usize,
    dts: &mut u64,
    out: &mut Vec<RawSample>,
) -> Result<(), ParseError> {
    let timescale = f64::from(track.timescale.max(1));
    let def_dur = traf
        .default_duration
        .unwrap_or(track.default_sample_duration);
    let def_size = traf.default_size.unwrap_or(track.default_sample_size);
    let def_flags = traf.default_flags.unwrap_or(track.default_sample_flags);

    for (idx, entry) in trun.entries.iter().enumerate() {
        let size = entry.size.unwrap_or(def_size) as usize;
        let duration_ticks = entry.duration.unwrap_or(def_dur);
        let flags = entry
            .flags
            .or_else(|| (idx == 0).then_some(trun.first_sample_flags).flatten())
            .unwrap_or(def_flags);
        let end = offset
            .checked_add(size)
            .filter(|&e| e <= mdat.len())
            .ok_or_else(|| ParseError("trun 样本字节超出 mdat 边界".into()))?;
        let raw_slice = &mdat[*offset..end];
        *offset = end;

        let hint_key = is_keyframe_from_flags(track.kind, flags);
        let (payload, is_keyframe) = format_sample_payload(&track.codec, raw_slice, hint_key)?;

        let sample_dts = (*dts as i128) - i128::from(track.edit_media_time);
        let sample_pts = (*dts as i128) + i128::from(entry.cto) - i128::from(track.edit_media_time);
        let delay_secs = hns_to_secs(track.edit_delay_100ns);
        out.push(RawSample {
            pts_secs: (sample_pts as f64) / timescale + delay_secs,
            dts_secs: (sample_dts as f64) / timescale + delay_secs,
            duration_secs: f64::from(duration_ticks) / timescale,
            is_keyframe,
            data: payload,
        });
        *dts = dts.saturating_add(u64::from(duration_ticks));
    }
    Ok(())
}

fn is_keyframe_from_flags(kind: TrackKind, flags: u32) -> bool {
    if kind == TrackKind::Audio {
        return true;
    }
    if flags == 0 {
        return false;
    }
    let depends_on = (flags >> 24) & 0x03;
    let is_non_sync = (flags >> 16) & 0x01;
    is_non_sync == 0 && depends_on != 1
}

fn format_sample_payload(
    codec: &TrackCodec,
    raw: &[u8],
    hint_keyframe: bool,
) -> Result<(Vec<u8>, bool), ParseError> {
    match codec {
        TrackCodec::Video(VideoCodec::H264 {
            nal_length_size,
            annex_b_header,
            ..
        }) => avcc_to_annex_b(raw, *nal_length_size, annex_b_header, false, hint_keyframe),
        TrackCodec::Video(VideoCodec::Hevc {
            nal_length_size,
            annex_b_header,
            ..
        }) => avcc_to_annex_b(raw, *nal_length_size, annex_b_header, true, hint_keyframe),
        TrackCodec::Video(_) => Ok((raw.to_vec(), hint_keyframe)),
        TrackCodec::Audio(_) => Ok((raw.to_vec(), true)),
    }
}

// ─── moov 子 Box 解析 ────────────────────────────────────────────────────────────────────────

fn parse_mvhd(body: &[u8]) -> Result<(u32, Option<f64>), ParseError> {
    if body.len() < 4 {
        return Err(ParseError("mvhd 过短".into()));
    }
    let version = body[0];
    let (ts, dur_ticks) = if version == 1 {
        if body.len() < 32 {
            return Err(ParseError("mvhd v1 过短".into()));
        }
        let ts = read_u32_be(body, 20)?;
        let dur = read_u64_be(body, 24)?;
        (ts, (dur != 0 && dur != u64::MAX).then_some(dur))
    } else {
        if body.len() < 20 {
            return Err(ParseError("mvhd v0 过短".into()));
        }
        let ts = read_u32_be(body, 12)?;
        let dur = read_u32_be(body, 16)?;
        (ts, (dur != 0 && dur != u32::MAX).then_some(u64::from(dur)))
    };
    let duration = dur_ticks
        .filter(|_| ts > 0)
        .map(|d| d as f64 / f64::from(ts));
    Ok((ts, duration))
}

fn parse_mvex(
    body: &[u8],
    mehd_ticks: &mut Option<u64>,
    trex_map: &mut HashMap<u32, TrexDefaults>,
) -> Result<(), ParseError> {
    for (tag, child) in iter_children(body)? {
        match &tag {
            b"mehd" if child.len() >= 8 => {
                let dur = if child[0] == 1 && child.len() >= 12 {
                    read_u64_be(child, 4)?
                } else {
                    u64::from(read_u32_be(child, 4)?)
                };
                if dur > 0 {
                    *mehd_ticks = Some(dur);
                }
            }
            b"trex" if child.len() >= 24 => {
                let track_id = read_u32_be(child, 4)?;
                trex_map.insert(
                    track_id,
                    TrexDefaults {
                        duration: read_u32_be(child, 12)?,
                        size: read_u32_be(child, 16)?,
                        flags: read_u32_be(child, 20)?,
                    },
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_trak(body: &[u8], mvhd_timescale: u32) -> Result<Option<TrackConfig>, ParseError> {
    let mut track_id = 0u32;
    let mut tkhd_dims = (0u32, 0u32);
    let mut mdia_body = None;
    let mut edts_body = None;
    for (tag, child) in iter_children(body)? {
        match &tag {
            b"tkhd" => {
                let (id, w, h) = parse_tkhd(child)?;
                track_id = id;
                tkhd_dims = (w, h);
            }
            b"edts" => edts_body = Some(child),
            b"mdia" => mdia_body = Some(child),
            _ => {}
        }
    }
    let Some(mdia) = mdia_body else {
        return Ok(None);
    };
    if track_id == 0 {
        return Ok(None);
    }
    let Some(mut track) = parse_mdia(mdia, track_id, tkhd_dims)? else {
        return Ok(None);
    };
    if let Some(edts) = edts_body {
        let (edit_media_time, edit_delay_100ns) = parse_edts(edts, mvhd_timescale)?;
        track.edit_media_time = edit_media_time;
        track.edit_delay_100ns = edit_delay_100ns;
    }
    Ok(Some(track))
}

/// 解析 `trak/edts/elst`（Edit List Box），提取前导空编辑延迟与媒体起始偏移。
fn parse_edts(body: &[u8], mvhd_timescale: u32) -> Result<(i64, i64), ParseError> {
    for (tag, child) in iter_children(body)? {
        if &tag == b"elst" {
            return parse_elst(child, mvhd_timescale);
        }
    }
    Ok((0, 0))
}

fn parse_elst(body: &[u8], mvhd_timescale: u32) -> Result<(i64, i64), ParseError> {
    if body.len() < 8 {
        return Ok((0, 0));
    }
    let version = body[0];
    let entry_count = read_u32_be(body, 4)? as usize;
    let entry_size = if version == 1 { 20usize } else { 12usize };
    let mut pos = 8usize;
    let mut edit_delay_100ns = 0i64;
    let mut edit_media_time = 0i64;
    for _ in 0..entry_count {
        if pos + entry_size > body.len() {
            break;
        }
        let (seg_dur, media_time, rate_int) = if version == 1 {
            let dur = read_u64_be(body, pos)?;
            let mt = read_i64_be(body, pos + 8)?;
            let rate = read_i16_be(body, pos + 16)?;
            (dur, mt, rate)
        } else {
            let dur = u64::from(read_u32_be(body, pos)?);
            let mt = i64::from(read_i32_be(body, pos + 4)?);
            let rate = read_i16_be(body, pos + 8)?;
            (dur, mt, rate)
        };
        pos += entry_size;
        if media_time == -1 {
            if mvhd_timescale > 0 {
                let hns =
                    (u128::from(seg_dur) * (HNS_PER_SEC as u128)) / u128::from(mvhd_timescale);
                edit_delay_100ns =
                    edit_delay_100ns.saturating_add(i64::try_from(hns).unwrap_or(i64::MAX));
            }
            continue;
        }
        if media_time >= 0 && rate_int >= 1 {
            edit_media_time = media_time;
            break;
        }
    }
    Ok((edit_media_time, edit_delay_100ns))
}

fn parse_tkhd(body: &[u8]) -> Result<(u32, u32, u32), ParseError> {
    if body.len() < 4 {
        return Err(ParseError("tkhd 过短".into()));
    }
    let version = body[0];
    let (id, dim_off) = if version == 1 {
        if body.len() < 96 {
            return Err(ParseError("tkhd v1 过短".into()));
        }
        (read_u32_be(body, 20)?, 88)
    } else {
        if body.len() < 84 {
            return Err(ParseError("tkhd v0 过短".into()));
        }
        (read_u32_be(body, 12)?, 76)
    };
    let width = read_u32_be(body, dim_off)? >> 16;
    let height = read_u32_be(body, dim_off + 4)? >> 16;
    Ok((id, width, height))
}

fn parse_mdia(
    body: &[u8],
    track_id: u32,
    tkhd_dims: (u32, u32),
) -> Result<Option<TrackConfig>, ParseError> {
    let mut timescale = 0u32;
    let mut kind = None;
    let mut minf_body = None;
    for (tag, child) in iter_children(body)? {
        match &tag {
            b"mdhd" => timescale = parse_mdhd_timescale(child)?,
            b"hdlr" if child.len() >= 12 => match &child[8..12] {
                b"vide" => kind = Some(TrackKind::Video),
                b"soun" => kind = Some(TrackKind::Audio),
                _ => {}
            },
            b"minf" => minf_body = Some(child),
            _ => {}
        }
    }
    let (Some(kind), Some(minf)) = (kind, minf_body) else {
        return Ok(None);
    };
    if timescale == 0 {
        return Err(ParseError("mdhd timescale 不能为 0".into()));
    }
    let stsd = find_stsd(minf)?;
    let Some(stsd) = stsd else {
        return Ok(None);
    };
    parse_stsd(stsd, track_id, kind, timescale, tkhd_dims)
}

fn parse_mdhd_timescale(body: &[u8]) -> Result<u32, ParseError> {
    if body.len() < 4 {
        return Err(ParseError("mdhd 过短".into()));
    }
    if body[0] == 1 {
        read_u32_be(body, 20)
    } else {
        read_u32_be(body, 12)
    }
}

fn find_stsd(minf: &[u8]) -> Result<Option<&[u8]>, ParseError> {
    for (tag, child) in iter_children(minf)? {
        if &tag == b"stbl" {
            for (stbl_tag, stbl_child) in iter_children(child)? {
                if &stbl_tag == b"stsd" {
                    return Ok(Some(stbl_child));
                }
            }
        }
    }
    Ok(None)
}

fn parse_stsd(
    body: &[u8],
    track_id: u32,
    kind: TrackKind,
    timescale: u32,
    tkhd_dims: (u32, u32),
) -> Result<Option<TrackConfig>, ParseError> {
    if body.len() < 8 {
        return Err(ParseError("stsd 过短".into()));
    }
    let entries = iter_children(&body[8..])?;
    for (entry_type, entry_body) in entries {
        match kind {
            TrackKind::Video => {
                if let Some(cfg) =
                    parse_video_entry(entry_type, entry_body, track_id, timescale, tkhd_dims)?
                {
                    return Ok(Some(cfg));
                }
            }
            TrackKind::Audio => {
                if let Some(cfg) = parse_audio_entry(entry_type, entry_body, track_id, timescale)? {
                    return Ok(Some(cfg));
                }
            }
        }
    }
    Ok(None)
}

fn parse_video_entry(
    entry_type: [u8; 4],
    body: &[u8],
    track_id: u32,
    timescale: u32,
    tkhd_dims: (u32, u32),
) -> Result<Option<TrackConfig>, ParseError> {
    if body.len() < 78 {
        return Err(ParseError("VisualSampleEntry 过短".into()));
    }
    let width = u32::from(read_u16_be(body, 24)?).max(tkhd_dims.0);
    let height = u32::from(read_u16_be(body, 26)?).max(tkhd_dims.1);
    let sub_boxes = iter_children(&body[78..])?;
    let codec = match &entry_type {
        b"avc1" | b"avc3" => {
            let avcc = find_child(&sub_boxes, b"avcC")
                .ok_or_else(|| ParseError("avc1/avc3 缺少 avcC".into()))?;
            parse_avcc(avcc)?
        }
        b"hvc1" | b"hev1" => {
            let hvcc = find_child(&sub_boxes, b"hvcC")
                .ok_or_else(|| ParseError("hvc1/hev1 缺少 hvcC".into()))?;
            parse_hvcc(hvcc)?
        }
        b"vp09" => {
            let vpcc = find_child(&sub_boxes, b"vpcC").unwrap_or(&[]);
            VideoCodec::Vp9 {
                codec_private: Arc::from(vpcc.to_vec()),
            }
        }
        b"av01" => {
            let av1c = find_child(&sub_boxes, b"av1C").unwrap_or(&[]);
            VideoCodec::Av1 {
                codec_private: Arc::from(av1c.to_vec()),
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(TrackConfig {
        track_id,
        kind: TrackKind::Video,
        timescale,
        codec: TrackCodec::Video(codec),
        width,
        height,
        sample_rate: 0,
        channels: 0,
        bits_per_sample: 0,
        default_sample_duration: 0,
        default_sample_size: 0,
        default_sample_flags: 0,
        edit_media_time: 0,
        edit_delay_100ns: 0,
        config_generation: 1,
    }))
}

fn parse_audio_entry(
    entry_type: [u8; 4],
    body: &[u8],
    track_id: u32,
    timescale: u32,
) -> Result<Option<TrackConfig>, ParseError> {
    if body.len() < 28 {
        return Err(ParseError("AudioSampleEntry 过短".into()));
    }
    let version = read_u16_be(body, 8)?;
    let mut channels = read_u16_be(body, 16)?;
    let bits_per_sample = read_u16_be(body, 18)?.max(16);
    let mut sample_rate = u32::from(read_u16_be(body, 24)?);
    let extra = match version {
        1 => 16usize,
        2 => 36usize,
        _ => 0usize,
    };
    let sub_start = 28 + extra;
    if body.len() < sub_start {
        return Err(ParseError("AudioSampleEntry 扩展头越界".into()));
    }
    let sub_boxes = iter_children(&body[sub_start..])?;
    let codec = match &entry_type {
        b"mp4a" => {
            let esds = find_child(&sub_boxes, b"esds")
                .ok_or_else(|| ParseError("mp4a 缺少 esds".into()))?;
            let (aac, asc_sr, asc_ch) = parse_esds(esds)?;
            if let Some(sr) = asc_sr {
                sample_rate = sr;
            }
            if let Some(ch) = asc_ch {
                channels = ch;
            }
            aac
        }
        b"Opus" => {
            let dops = find_child(&sub_boxes, b"dOps")
                .ok_or_else(|| ParseError("Opus 缺少 dOps".into()))?;
            let (opus, dops_ch) = parse_dops(dops)?;
            channels = dops_ch.max(1);
            sample_rate = 48_000;
            opus
        }
        _ => return Ok(None),
    };
    Ok(Some(TrackConfig {
        track_id,
        kind: TrackKind::Audio,
        timescale,
        codec: TrackCodec::Audio(codec),
        width: 0,
        height: 0,
        sample_rate: sample_rate.max(timescale),
        channels: channels.max(1),
        bits_per_sample,
        default_sample_duration: 0,
        default_sample_size: 0,
        default_sample_flags: 0,
        edit_media_time: 0,
        edit_delay_100ns: 0,
        config_generation: 1,
    }))
}

// ─── moof / traf / tfhd / tfdt / trun 解析 ───────────────────────────────────────────────────

fn parse_moof(body: &[u8]) -> Result<Vec<ParsedTraf>, ParseError> {
    let mut trafs = Vec::new();
    for (tag, child) in iter_children(body)? {
        if &tag == b"traf" {
            trafs.push(parse_traf(child)?);
        }
    }
    Ok(trafs)
}

fn parse_traf(body: &[u8]) -> Result<ParsedTraf, ParseError> {
    let mut track_id = 0u32;
    let mut base_decode_time = None;
    let mut default_duration = None;
    let mut default_size = None;
    let mut default_flags = None;
    let mut truns = Vec::new();
    for (tag, child) in iter_children(body)? {
        match &tag {
            b"tfhd" => {
                let parsed = parse_tfhd(child)?;
                track_id = parsed.track_id;
                default_duration = parsed.default_duration;
                default_size = parsed.default_size;
                default_flags = parsed.default_flags;
            }
            b"tfdt" => base_decode_time = Some(parse_tfdt(child)?),
            b"trun" => truns.push(parse_trun(child)?),
            _ => {}
        }
    }
    if track_id == 0 {
        return Err(ParseError("traf 缺少有效的 tfhd track_id".into()));
    }
    Ok(ParsedTraf {
        track_id,
        base_decode_time,
        default_duration,
        default_size,
        default_flags,
        truns,
    })
}

struct ParsedTfhd {
    track_id: u32,
    default_duration: Option<u32>,
    default_size: Option<u32>,
    default_flags: Option<u32>,
}

fn parse_tfhd(body: &[u8]) -> Result<ParsedTfhd, ParseError> {
    if body.len() < 8 {
        return Err(ParseError("tfhd 过短".into()));
    }
    let flags = read_u32_be(body, 0)? & 0x00FF_FFFF;
    let track_id = read_u32_be(body, 4)?;
    let mut pos = 8usize;
    if flags & 0x000001 != 0 {
        pos += 8; // base_data_offset
    }
    if flags & 0x000002 != 0 {
        pos += 4; // sample_description_index
    }
    let default_duration = if flags & 0x000008 != 0 {
        let v = read_u32_be(body, pos)?;
        pos += 4;
        Some(v)
    } else {
        None
    };
    let default_size = if flags & 0x000010 != 0 {
        let v = read_u32_be(body, pos)?;
        pos += 4;
        Some(v)
    } else {
        None
    };
    let default_flags = if flags & 0x000020 != 0 {
        Some(read_u32_be(body, pos)?)
    } else {
        None
    };
    Ok(ParsedTfhd {
        track_id,
        default_duration,
        default_size,
        default_flags,
    })
}

fn parse_tfdt(body: &[u8]) -> Result<u64, ParseError> {
    if body.len() < 8 {
        return Err(ParseError("tfdt 过短".into()));
    }
    if body[0] == 1 {
        read_u64_be(body, 4)
    } else {
        Ok(u64::from(read_u32_be(body, 4)?))
    }
}

fn parse_trun(body: &[u8]) -> Result<ParsedTrun, ParseError> {
    if body.len() < 8 {
        return Err(ParseError("trun 过短".into()));
    }
    let version = body[0];
    let flags = read_u32_be(body, 0)? & 0x00FF_FFFF;
    let sample_count = read_u32_be(body, 4)? as usize;
    let mut pos = 8usize;
    let data_offset = if flags & 0x000001 != 0 {
        let v = read_i32_be(body, pos)?;
        pos += 4;
        Some(v)
    } else {
        None
    };
    let first_sample_flags = if flags & 0x000004 != 0 {
        let v = read_u32_be(body, pos)?;
        pos += 4;
        Some(v)
    } else {
        None
    };
    let per_sample_bytes = [0x0100u32, 0x0200, 0x0400, 0x0800]
        .into_iter()
        .filter(|mask| flags & mask != 0)
        .count()
        * 4;
    let needed = sample_count
        .checked_mul(per_sample_bytes)
        .and_then(|n| pos.checked_add(n))
        .ok_or_else(|| ParseError("trun 样本表长度溢出".into()))?;
    if needed > body.len() {
        return Err(ParseError("trun 样本表截断".into()));
    }
    let mut entries = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        let mut entry = TrunEntry::default();
        if flags & 0x000100 != 0 {
            entry.duration = Some(read_u32_be(body, pos)?);
            pos += 4;
        }
        if flags & 0x000200 != 0 {
            entry.size = Some(read_u32_be(body, pos)?);
            pos += 4;
        }
        if flags & 0x000400 != 0 {
            entry.flags = Some(read_u32_be(body, pos)?);
            pos += 4;
        }
        if flags & 0x000800 != 0 {
            entry.cto = if version == 0 {
                i64::from(read_u32_be(body, pos)?)
            } else {
                i64::from(read_i32_be(body, pos)?)
            };
            pos += 4;
        }
        entries.push(entry);
    }
    Ok(ParsedTrun {
        data_offset,
        first_sample_flags,
        entries,
    })
}

// ─── Box 遍历与安全读取工具 ─────────────────────────────────────────────────────────────────

enum BoxHeader {
    NeedMore,
    Ready {
        box_type: [u8; 4],
        header_len: usize,
        total_len: usize,
    },
}

fn read_box_header(buf: &[u8]) -> Result<BoxHeader, ParseError> {
    if buf.len() < 8 {
        return Ok(BoxHeader::NeedMore);
    }
    let size32 = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let box_type = [buf[4], buf[5], buf[6], buf[7]];
    let (header_len, total_len) = if size32 == 1 {
        if buf.len() < 16 {
            return Ok(BoxHeader::NeedMore);
        }
        let size64 = read_u64_be(buf, 8)?;
        let total = usize::try_from(size64).map_err(|_| ParseError("Box 64 位长度溢出".into()))?;
        (16usize, total)
    } else if size32 == 0 {
        return Err(ParseError("MSE fMP4 不允许无长度顶层 Box (size=0)".into()));
    } else {
        (8usize, size32 as usize)
    };
    if total_len < header_len || total_len > MAX_BOX_SIZE {
        return Err(ParseError(format!("非法 ISO BMFF Box 长度: {total_len}")));
    }
    Ok(BoxHeader::Ready {
        box_type,
        header_len,
        total_len,
    })
}

type BoxChild<'a> = ([u8; 4], &'a [u8]);

fn iter_children(buf: &[u8]) -> Result<Vec<BoxChild<'_>>, ParseError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        if buf.len() - pos < 8 {
            break;
        }
        let slice = &buf[pos..];
        let size32 = u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]);
        let tag = [slice[4], slice[5], slice[6], slice[7]];
        let (hdr, total) = if size32 == 1 {
            if slice.len() < 16 {
                return Err(ParseError("子 Box 64 位头部截断".into()));
            }
            let total = usize::try_from(read_u64_be(slice, 8)?)
                .map_err(|_| ParseError("子 Box 长度溢出".into()))?;
            (16usize, total)
        } else if size32 == 0 {
            (8usize, slice.len())
        } else {
            (8usize, size32 as usize)
        };
        if total < hdr || total > slice.len() {
            return Err(ParseError("子 Box 长度越界".into()));
        }
        out.push((tag, &slice[hdr..total]));
        pos += total;
    }
    Ok(out)
}

fn find_child<'a>(children: &[([u8; 4], &'a [u8])], tag: &[u8; 4]) -> Option<&'a [u8]> {
    children
        .iter()
        .find_map(|(t, body)| (t == tag).then_some(*body))
}

fn read_u16_be(buf: &[u8], off: usize) -> Result<u16, ParseError> {
    let s = buf
        .get(off..off + 2)
        .ok_or_else(|| ParseError("读取 u16 越界".into()))?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}

fn read_u32_be(buf: &[u8], off: usize) -> Result<u32, ParseError> {
    let s = buf
        .get(off..off + 4)
        .ok_or_else(|| ParseError("读取 u32 越界".into()))?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32_be(buf: &[u8], off: usize) -> Result<i32, ParseError> {
    let s = buf
        .get(off..off + 4)
        .ok_or_else(|| ParseError("读取 i32 越界".into()))?;
    Ok(i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i16_be(buf: &[u8], off: usize) -> Result<i16, ParseError> {
    let s = buf
        .get(off..off + 2)
        .ok_or_else(|| ParseError("读取 i16 越界".into()))?;
    Ok(i16::from_be_bytes([s[0], s[1]]))
}

fn read_u64_be(buf: &[u8], off: usize) -> Result<u64, ParseError> {
    let s = buf
        .get(off..off + 8)
        .ok_or_else(|| ParseError("读取 u64 越界".into()))?;
    Ok(u64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_i64_be(buf: &[u8], off: usize) -> Result<i64, ParseError> {
    let s = buf
        .get(off..off + 8)
        .ok_or_else(|| ParseError("读取 i64 越界".into()))?;
    Ok(i64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}
