//! 纯 Rust 合法 ISO BMFF / fMP4 与最小合规范 H.264 (`I_PCM`) / AAC-LC 码流构造器，
//! 供 M2 解封装/缓冲单测与 M3 Windows Media Foundation 真机硬解端到端测试共用。

/// 1 帧 1024 样本的 48kHz 立体声 Raw AAC-LC 静音帧（ISO 14496-3 `ID_CPE` with `max_sfb=0` + `ID_END`）。
pub(crate) const AAC_LC_48K_STEREO_SILENCE: &[u8] = &[0x21, 0x00, 0x00, 0x00, 0x00, 0x1C];
/// 对应的 2 字节 `AudioSpecificConfig`（AAC-LC = 2, 48kHz idx = 3, stereo = 2）。
pub(crate) const AAC_LC_48K_STEREO_ASC: &[u8] = &[0x11, 0x90];

/// 极简 MSB 位写入器（自动插入 H.264 防竞争字节 `00 00 03`）。
struct BitWriter {
    buf: Vec<u8>,
    cur: u8,
    bits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            cur: 0,
            bits: 0,
        }
    }

    fn write_bit(&mut self, bit: u8) {
        self.cur = (self.cur << 1) | (bit & 1);
        self.bits += 1;
        if self.bits == 8 {
            self.buf.push(self.cur);
            self.cur = 0;
            self.bits = 0;
        }
    }

    fn write_bits(&mut self, val: u32, count: u8) {
        for shift in (0..count).rev() {
            self.write_bit(((val >> shift) & 1) as u8);
        }
    }

    fn write_ue(&mut self, val: u32) {
        let code = val + 1;
        let bits = 32 - code.leading_zeros();
        for _ in 0..(bits - 1) {
            self.write_bit(0);
        }
        self.write_bits(code, bits as u8);
    }

    fn write_se(&mut self, val: i32) {
        let mapped = if val <= 0 {
            (-val * 2) as u32
        } else {
            (val * 2 - 1) as u32
        };
        self.write_ue(mapped);
    }

    fn align_zero(&mut self) {
        while self.bits != 0 {
            self.write_bit(0);
        }
    }

    fn finish_rbsp(mut self) -> Vec<u8> {
        self.write_bit(1); // rbsp_stop_one_bit
        self.align_zero();
        emulation_prevent(&self.buf)
    }

    fn into_bytes_with_epb(self) -> Vec<u8> {
        emulation_prevent(&self.buf)
    }
}

fn emulation_prevent(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 8);
    let mut zeros = 0u32;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

/// 构造 ITU-T H.264 Baseline Profile SPS NALU（不含起始码，宽高须为 16 的倍数）。
pub(crate) fn h264_sps(width: u32, height: u32) -> Vec<u8> {
    let mb_w = (width / 16).max(1);
    let mb_h = (height / 16).max(1);
    let mut w = BitWriter::new();
    w.write_bits(0x67, 8); // NAL header: ref=3, type=7 (SPS)
    w.write_bits(66, 8); // profile_idc = Baseline
    w.write_bits(0xC0, 8); // constraint_set0_flag=1, constraint_set1_flag=1
    w.write_bits(30, 8); // level_idc = 3.0
    w.write_ue(0); // seq_parameter_set_id
    w.write_ue(0); // log2_max_frame_num_minus4 (= 4)
    w.write_ue(2); // pic_order_cnt_type = 2 (无需 POC 字段)
    w.write_ue(1); // max_num_ref_frames
    w.write_bit(0); // gaps_in_frame_num_value_allowed_flag
    w.write_ue(mb_w - 1); // pic_width_in_mbs_minus1
    w.write_ue(mb_h - 1); // pic_height_in_map_units_minus1
    w.write_bit(1); // frame_mbs_only_flag = 1
    w.write_bit(0); // direct_8x8_inference_flag
    w.write_bit(0); // frame_cropping_flag
    w.write_bit(0); // vui_parameters_present_flag
    w.finish_rbsp()
}

/// 构造 ITU-T H.264 Baseline Profile PPS NALU（不含起始码）。
pub(crate) fn h264_pps() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_bits(0x68, 8); // NAL header: ref=3, type=8 (PPS)
    w.write_ue(0); // pic_parameter_set_id
    w.write_ue(0); // seq_parameter_set_id
    w.write_bit(0); // entropy_coding_mode_flag = 0 (CAVLC)
    w.write_bit(0); // bottom_field_pic_order_in_frame_present_flag
    w.write_ue(0); // num_slice_groups_minus1
    w.write_ue(0); // num_ref_idx_l0_default_active_minus1
    w.write_ue(0); // num_ref_idx_l1_default_active_minus1
    w.write_bit(0); // weighted_pred_flag
    w.write_bits(0, 2); // weighted_bipred_idc
    w.write_se(0); // pic_init_qp_minus26
    w.write_se(0); // pic_init_qs_minus26
    w.write_se(0); // chroma_qp_index_offset
    w.write_bit(0); // deblocking_filter_control_present_flag
    w.write_bit(0); // constrained_intra_pred_flag
    w.write_bit(0); // redundant_pic_cnt_present_flag
    w.finish_rbsp()
}

/// 构造一帧合法的 H.264 `I_PCM` 纯色 IDR NALU（AVCC 4 字节大端长度前缀格式）。
pub(crate) fn h264_avcc_idr_frame(
    width: u32,
    height: u32,
    y: u8,
    cb: u8,
    cr: u8,
    idr_id: u32,
) -> Vec<u8> {
    let mb_count = (width / 16).max(1) * (height / 16).max(1);
    let mut w = BitWriter::new();
    w.write_bits(0x65, 8); // NAL header: ref=3, type=5 (IDR)
    w.write_ue(0); // first_mb_in_slice
    w.write_ue(7); // slice_type = 7 (I slice, all slices I)
    w.write_ue(0); // pic_parameter_set_id
    w.write_bits(0, 4); // frame_num (4 bits since log2_max_frame_num=4)
    w.write_ue(idr_id); // idr_pic_id
    w.write_bit(0); // no_output_of_prior_pics_flag
    w.write_bit(0); // long_term_reference_flag
    w.write_se(0); // slice_qp_delta
    for _ in 0..mb_count {
        w.write_ue(25); // mb_type = I_PCM
        w.align_zero();
        for _ in 0..256 {
            w.buf.push(y);
        }
        for _ in 0..64 {
            w.buf.push(cb);
        }
        for _ in 0..64 {
            w.buf.push(cr);
        }
    }
    w.write_bit(1); // rbsp_stop_one_bit
    w.align_zero();
    let nal = w.into_bytes_with_epb();
    let mut avcc = Vec::with_capacity(4 + nal.len());
    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
    avcc.extend_from_slice(&nal);
    avcc
}

// ─── ISO BMFF Box 构造工具 ───────────────────────────────────────────────────────────────────

pub(crate) fn mp4_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
    out
}

fn full_box(tag: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + body.len());
    let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
    payload.extend_from_slice(&vf.to_be_bytes());
    payload.extend_from_slice(body);
    mp4_box(tag, &payload)
}

fn ftyp_box() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"isom");
    b.extend_from_slice(&512u32.to_be_bytes());
    b.extend_from_slice(b"isomiso5dash");
    mp4_box(b"ftyp", &b)
}

fn mvhd_box(timescale: u32, duration: u32) -> Vec<u8> {
    let mut b = vec![0u8; 96];
    b[8..12].copy_from_slice(&timescale.to_be_bytes());
    b[12..16].copy_from_slice(&duration.to_be_bytes());
    b[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    b[20..22].copy_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    b[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // matrix[0]
    b[48..52].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // matrix[4]
    b[64..68].copy_from_slice(&0x4000_0000u32.to_be_bytes()); // matrix[8]
    b[92..96].copy_from_slice(&3u32.to_be_bytes()); // next_track_ID
    full_box(b"mvhd", 0, 0, &b)
}

fn tkhd_box(track_id: u32, width: u32, height: u32) -> Vec<u8> {
    let mut b = vec![0u8; 80];
    b[8..12].copy_from_slice(&track_id.to_be_bytes());
    b[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    b[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    b[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    b[72..76].copy_from_slice(&(width << 16).to_be_bytes());
    b[76..80].copy_from_slice(&(height << 16).to_be_bytes());
    full_box(b"tkhd", 0, 0x000003, &b)
}

fn mdhd_box(timescale: u32) -> Vec<u8> {
    let mut b = vec![0u8; 20];
    b[8..12].copy_from_slice(&timescale.to_be_bytes());
    full_box(b"mdhd", 0, 0, &b)
}

fn hdlr_box(handler: &[u8; 4]) -> Vec<u8> {
    let mut b = vec![0u8; 21];
    b[4..8].copy_from_slice(handler);
    full_box(b"hdlr", 0, 0, &b)
}

fn avcc_box(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut b = vec![
        1, // configurationVersion
        *sps.get(1).unwrap_or(&66),
        *sps.get(2).unwrap_or(&0xC0),
        *sps.get(3).unwrap_or(&30),
        0xFF, // 4-byte NAL length
        0xE1, // 1 SPS
    ];
    b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    b.extend_from_slice(sps);
    b.push(1); // 1 PPS
    b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    b.extend_from_slice(pps);
    mp4_box(b"avcC", &b)
}

fn esds_box(asc: &[u8]) -> Vec<u8> {
    let dec_spec = [vec![0x05, asc.len() as u8], asc.to_vec()].concat();
    let mut dec_cfg = vec![0x04, (13 + dec_spec.len()) as u8];
    dec_cfg.push(0x40); // MPEG-4 Audio
    dec_cfg.push(0x15); // AudioStream
    dec_cfg.extend_from_slice(&[0, 0, 0]); // bufferSizeDB
    dec_cfg.extend_from_slice(&128_000u32.to_be_bytes()); // maxBitrate
    dec_cfg.extend_from_slice(&128_000u32.to_be_bytes()); // avgBitrate
    dec_cfg.extend_from_slice(&dec_spec);

    let sl = [0x06u8, 0x01, 0x02];
    let mut es = vec![0x03, (3 + dec_cfg.len() + sl.len()) as u8];
    es.extend_from_slice(&1u16.to_be_bytes()); // ES_ID
    es.push(0); // flags
    es.extend_from_slice(&dec_cfg);
    es.extend_from_slice(&sl);
    full_box(b"esds", 0, 0, &es)
}

fn video_trak_box(track_id: u32, timescale: u32, width: u32, height: u32) -> Vec<u8> {
    let sps = h264_sps(width, height);
    let pps = h264_pps();
    let mut entry = vec![0u8; 78];
    entry[6..8].copy_from_slice(&1u16.to_be_bytes()); // data_ref_index
    entry[24..26].copy_from_slice(&(width as u16).to_be_bytes());
    entry[26..28].copy_from_slice(&(height as u16).to_be_bytes());
    entry[28..32].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    entry[32..36].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    entry[40..42].copy_from_slice(&1u16.to_be_bytes());
    entry[74..76].copy_from_slice(&0x0018u16.to_be_bytes());
    entry[76..78].copy_from_slice(&0xFFFFu16.to_be_bytes());
    entry.extend_from_slice(&avcc_box(&sps, &pps));
    let avc1 = mp4_box(b"avc1", &entry);

    let mut stsd_body = Vec::new();
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&avc1);
    let stsd = full_box(b"stsd", 0, 0, &stsd_body);
    let stbl = mp4_box(b"stbl", &stsd);
    let minf = mp4_box(b"minf", &stbl);
    let mdia = mp4_box(
        b"mdia",
        &[mdhd_box(timescale), hdlr_box(b"vide"), minf].concat(),
    );
    mp4_box(b"trak", &[tkhd_box(track_id, width, height), mdia].concat())
}

fn audio_trak_box(
    track_id: u32,
    timescale: u32,
    channels: u16,
    sample_rate: u32,
    asc: &[u8],
) -> Vec<u8> {
    let mut entry = vec![0u8; 28];
    entry[6..8].copy_from_slice(&1u16.to_be_bytes());
    entry[16..18].copy_from_slice(&channels.to_be_bytes());
    entry[18..20].copy_from_slice(&16u16.to_be_bytes());
    entry[24..26].copy_from_slice(&(sample_rate as u16).to_be_bytes());
    entry.extend_from_slice(&esds_box(asc));
    let mp4a = mp4_box(b"mp4a", &entry);

    let mut stsd_body = Vec::new();
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&mp4a);
    let stsd = full_box(b"stsd", 0, 0, &stsd_body);
    let stbl = mp4_box(b"stbl", &stsd);
    let minf = mp4_box(b"minf", &stbl);
    let mdia = mp4_box(
        b"mdia",
        &[mdhd_box(timescale), hdlr_box(b"soun"), minf].concat(),
    );
    mp4_box(b"trak", &[tkhd_box(track_id, 0, 0), mdia].concat())
}

fn trex_box(track_id: u32, def_dur: u32) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&track_id.to_be_bytes());
    b.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    b.extend_from_slice(&def_dur.to_be_bytes());
    b.extend_from_slice(&0u32.to_be_bytes());
    b.extend_from_slice(&0u32.to_be_bytes());
    full_box(b"trex", 0, 0, &b)
}

/// 构造带 `edts/elst`（跳过 `media_time` ticks 编码延迟）的 H.264 视频 init segment。
pub(crate) fn video_init_segment_with_elst(
    track_id: u32,
    timescale: u32,
    width: u32,
    height: u32,
    duration_ticks: u32,
    edit_media_time: i32,
) -> Vec<u8> {
    let mut elst_body = Vec::new();
    elst_body.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
    elst_body.extend_from_slice(&duration_ticks.to_be_bytes()); // segment_duration
    elst_body.extend_from_slice(&edit_media_time.to_be_bytes()); // media_time
    elst_body.extend_from_slice(&1i16.to_be_bytes()); // media_rate_integer
    elst_body.extend_from_slice(&0i16.to_be_bytes()); // media_rate_fraction
    let elst = full_box(b"elst", 0, 0, &elst_body);
    let edts = mp4_box(b"edts", &elst);

    let base_trak = video_trak_box(track_id, timescale, width, height);
    let trak_children = &base_trak[8..];
    let trak = mp4_box(b"trak", &[&edts[..], trak_children].concat());
    let mvex = mp4_box(b"mvex", &trex_box(track_id, 0));
    let moov = mp4_box(
        b"moov",
        &[mvhd_box(timescale, duration_ticks), trak, mvex].concat(),
    );
    [ftyp_box(), moov].concat()
}

/// 构造 H.264 视频 init segment（`ftyp + moov`）。
pub(crate) fn video_init_segment(
    track_id: u32,
    timescale: u32,
    width: u32,
    height: u32,
    duration_ticks: u32,
) -> Vec<u8> {
    let mvex = mp4_box(b"mvex", &trex_box(track_id, 0));
    let moov = mp4_box(
        b"moov",
        &[
            mvhd_box(timescale, duration_ticks),
            video_trak_box(track_id, timescale, width, height),
            mvex,
        ]
        .concat(),
    );
    [ftyp_box(), moov].concat()
}

/// 构造 AAC 音频 init segment（`ftyp + moov`）。
pub(crate) fn audio_init_segment(
    track_id: u32,
    sample_rate: u32,
    channels: u16,
    duration_ticks: u32,
) -> Vec<u8> {
    let mvex = mp4_box(b"mvex", &trex_box(track_id, 1024));
    let moov = mp4_box(
        b"moov",
        &[
            mvhd_box(sample_rate, duration_ticks),
            audio_trak_box(
                track_id,
                sample_rate,
                channels,
                sample_rate,
                AAC_LC_48K_STEREO_ASC,
            ),
            mvex,
        ]
        .concat(),
    );
    [ftyp_box(), moov].concat()
}

/// 构造一个媒体分片样本定义。
pub(crate) struct TestSample<'a> {
    pub duration: u32,
    pub is_keyframe: bool,
    pub cto: i32,
    pub data: &'a [u8],
}

/// 构造单个轨道的 fMP4 media segment（`moof + mdat`，使用 `trun` v1 支持带符号 B 帧 CTO）。
pub(crate) fn media_segment(
    seq: u32,
    track_id: u32,
    base_decode_time: u64,
    samples: &[TestSample<'_>],
) -> Vec<u8> {
    let mfhd = full_box(b"mfhd", 0, 0, &seq.to_be_bytes());
    let tfhd = full_box(b"tfhd", 0, 0x020000, &track_id.to_be_bytes());
    let tfdt = full_box(b"tfdt", 1, 0, &base_decode_time.to_be_bytes());

    let mut mdat_payload = Vec::new();
    let trun_flags = 0x000001 | 0x000100 | 0x000200 | 0x000400 | 0x000800;
    let build_trun = |data_offset: i32| {
        let mut b = Vec::new();
        b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        b.extend_from_slice(&data_offset.to_be_bytes());
        for s in samples {
            b.extend_from_slice(&s.duration.to_be_bytes());
            b.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
            // depends_on=2(I)/1(P), is_non_sync=0(key)/1(non-key)
            let flags: u32 = if s.is_keyframe {
                0x0200_0000
            } else {
                0x0101_0000
            };
            b.extend_from_slice(&flags.to_be_bytes());
            b.extend_from_slice(&s.cto.to_be_bytes());
        }
        full_box(b"trun", 1, trun_flags, &b)
    };
    for s in samples {
        mdat_payload.extend_from_slice(s.data);
    }
    let probe_trun = build_trun(0);
    let probe_traf = mp4_box(b"traf", &[tfhd.clone(), tfdt.clone(), probe_trun].concat());
    let probe_moof = mp4_box(b"moof", &[mfhd.clone(), probe_traf].concat());
    let data_offset = (probe_moof.len() + 8) as i32; // moof_size + mdat 8B header

    let trun = build_trun(data_offset);
    let traf = mp4_box(b"traf", &[tfhd, tfdt, trun].concat());
    let moof = mp4_box(b"moof", &[mfhd, traf].concat());
    let mdat = mp4_box(b"mdat", &mdat_payload);
    [moof, mdat].concat()
}
