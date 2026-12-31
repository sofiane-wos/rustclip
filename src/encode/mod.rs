pub mod h264;
pub mod mp4;

use anyhow::{Context, Result};
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION};

/// RAII wrapper for Media Foundation initialization on the current thread/process.
pub struct MfGuard;

impl MfGuard {
    pub fn start() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.context("MFStartup failed")?;
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

/// Packs two `u32` values into a `u64` (equivalent to Win32 `MFSetAttributeSize` / `MFSetAttributeRatio`).
#[inline]
pub fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// A single compressed Annex-B H.264 video packet.
#[derive(Clone, Debug)]
pub struct EncodedVideoPacket {
    pub data: Vec<u8>,
    pub pts_hns: i64,
    pub duration_hns: i64,
    pub is_keyframe: bool,
}

/// Iterates over Annex-B NAL units (`00 00 01` or `00 00 00 01` prefixed),
/// returning slices of each NALU payload (without the start code).
fn iter_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut start_positions = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                start_positions.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                start_positions.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nalus = Vec::with_capacity(start_positions.len());
    for (idx, &(_, payload_start)) in start_positions.iter().enumerate() {
        let end = start_positions
            .get(idx + 1)
            .map(|&(next_sc, _)| next_sc)
            .unwrap_or(data.len());
        if payload_start < end {
            nalus.push(&data[payload_start..end]);
        }
    }
    nalus
}

/// Extracts SPS (NAL type 7) and PPS (NAL type 8) from an Annex-B H.264 packet
/// and formats them with 4-byte Annex-B start codes for `MF_MT_MPEG_SEQUENCE_HEADER`.
pub fn extract_annex_b_sps_pps(data: &[u8]) -> Option<Vec<u8>> {
    let mut sps: Option<&[u8]> = None;
    let mut pps: Option<&[u8]> = None;

    for nalu in iter_annex_b_nalus(data) {
        if nalu.is_empty() {
            continue;
        }
        match nalu[0] & 0x1F {
            7 if sps.is_none() => sps = Some(nalu),
            8 if pps.is_none() => pps = Some(nalu),
            _ => {}
        }
    }

    let (sps, pps) = (sps?, pps?);
    let mut out = Vec::with_capacity(8 + sps.len() + pps.len());
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(sps);
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(pps);
    Some(out)
}

/// Returns true if the Annex-B packet contains an IDR slice (NAL unit type 5).
pub fn contains_idr_nalu(data: &[u8]) -> bool {
    iter_annex_b_nalus(data)
        .iter()
        .any(|nalu| !nalu.is_empty() && (nalu[0] & 0x1F) == 5)
}
