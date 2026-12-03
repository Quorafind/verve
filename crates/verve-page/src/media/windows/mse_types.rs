//! 将跨平台 MSE [`TrackConfig`] / [`EncodedSample`] 转换为 Windows Media Foundation
//! 的 [`IMFMediaType`] 与 [`IMFSample`]。

use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_USER_DATA,
    MFAudioFormat_AAC, MFAudioFormat_Opus, MFMediaType_Audio, MFMediaType_Video,
    MFSampleExtension_CleanPoint, MFSampleExtension_Discontinuity, MFSampleExtension_Token,
    MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_VP90,
    MFVideoInterlace_Progressive,
};
use windows::core::{IUnknown, Result as WinResult};

use super::loader::MfLibrary;
use crate::media::mse::types::{AudioCodec, EncodedSample, TrackCodec, TrackConfig, VideoCodec};

/// 按 Media Foundation `MFSetAttributeSize` / `MFSetAttributeRatio` 规范打包双 32 位值为 `u64`。
#[inline]
fn pack_u64(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

/// 由跨平台 [`TrackConfig`] 构造对应的 Media Foundation [`IMFMediaType`]。
pub(crate) fn build_media_type(mf: &MfLibrary, cfg: &TrackConfig) -> WinResult<IMFMediaType> {
    let mt = mf.create_media_type()?;
    match &cfg.codec {
        TrackCodec::Video(video) => configure_video_type(&mt, cfg, video)?,
        TrackCodec::Audio(audio) => configure_audio_type(&mt, cfg, audio)?,
    }
    Ok(mt)
}

fn configure_video_type(mt: &IMFMediaType, cfg: &TrackConfig, video: &VideoCodec) -> WinResult<()> {
    let subtype = match video {
        VideoCodec::H264 { .. } => &MFVideoFormat_H264,
        VideoCodec::Hevc { .. } => &MFVideoFormat_HEVC,
        VideoCodec::Vp9 { .. } => &MFVideoFormat_VP90,
        VideoCodec::Av1 { .. } => &MFVideoFormat_AV1,
    };
    let (fps_num, fps_den) = if cfg.default_sample_duration > 0 && cfg.timescale > 0 {
        (cfg.timescale, cfg.default_sample_duration)
    } else {
        (30, 1)
    };
    // SAFETY: `mt` 为有效 `IMFMediaType`，写入符合 MF 契约的视频类型属性。
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        if cfg.width > 0 && cfg.height > 0 {
            mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(cfg.width, cfg.height))?;
        }
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps_num, fps_den))?;
        match video {
            VideoCodec::H264 { annex_b_header, .. } | VideoCodec::Hevc { annex_b_header, .. }
                if !annex_b_header.is_empty() =>
            {
                mt.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, annex_b_header)?;
            }
            VideoCodec::Vp9 { codec_private } | VideoCodec::Av1 { codec_private }
                if !codec_private.is_empty() =>
            {
                mt.SetBlob(&MF_MT_USER_DATA, codec_private)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn configure_audio_type(mt: &IMFMediaType, cfg: &TrackConfig, audio: &AudioCodec) -> WinResult<()> {
    let channels = u32::from(cfg.channels.max(1));
    let sample_rate = cfg.sample_rate.max(8_000);
    // SAFETY: `mt` 为有效 `IMFMediaType`，写入符合 MF 契约的音频类型属性。
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        match audio {
            AudioCodec::Aac {
                heaac_waveinfo_user_data,
                ..
            } => {
                mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xFE)?;
                if !heaac_waveinfo_user_data.is_empty() {
                    mt.SetBlob(&MF_MT_USER_DATA, heaac_waveinfo_user_data)?;
                }
            }
            AudioCodec::Opus { opus_head } => {
                mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Opus)?;
                if !opus_head.is_empty() {
                    mt.SetBlob(&MF_MT_USER_DATA, opus_head)?;
                }
            }
        }
    }
    Ok(())
}

/// 将一帧 [`EncodedSample`] 封装为 Media Foundation [`IMFSample`]。
pub(crate) fn build_mf_sample(
    mf: &MfLibrary,
    encoded: &EncodedSample,
    token: Option<&IUnknown>,
    discontinuity: bool,
) -> WinResult<IMFSample> {
    let sample = mf.create_sample()?;
    let len = encoded.data.len() as u32;
    let buffer = mf.create_memory_buffer(len.max(1))?;
    // SAFETY: 锁住新创建的 `IMFMediaBuffer` 写入 `encoded.data` 后立即解锁并设置有效长度。
    unsafe {
        let mut dst = std::ptr::null_mut();
        buffer.Lock(&mut dst, None, None)?;
        if !encoded.data.is_empty() && !dst.is_null() {
            std::ptr::copy_nonoverlapping(encoded.data.as_ptr(), dst, encoded.data.len());
        }
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(encoded.pts_100ns)?;
        sample.SetSampleDuration(encoded.duration_100ns)?;
        if encoded.is_keyframe {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        if discontinuity {
            sample.SetUINT32(&MFSampleExtension_Discontinuity, 1)?;
        }
        if let Some(tok) = token {
            sample.SetUnknown(&MFSampleExtension_Token, tok)?;
        }
    }
    Ok(sample)
}
