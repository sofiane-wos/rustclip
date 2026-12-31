use std::collections::VecDeque;

use crate::capture::audio::AudioPcmPacket;
use crate::encode::EncodedVideoPacket;

/// 100-nanosecond units per second (Media Foundation time base).
const HNS_PER_SEC: i64 = 10_000_000;

/// Extra headroom kept in RAM beyond the requested clip length so we almost
/// always have an IDR keyframe sitting at or before the target cut point.
const KEYFRAME_HEADROOM_SECS: u64 = 4;

/// Compressed H.264 + PCM ring buffer for instant replay clipping.
/// Stores encoded H.264 packets in RAM so memory stays very small
/// (e.g., ~50 MB for 30s at 1080p60 14 Mbps, ~0 MB when idle).
pub struct ReplayBuffer {
    video: VecDeque<EncodedVideoPacket>,
    audio: VecDeque<AudioPcmPacket>,
    max_duration_hns: i64,
    total_bytes: usize,
}

impl ReplayBuffer {
    pub fn new(target_secs: u64) -> Self {
        Self {
            video: VecDeque::new(),
            audio: VecDeque::new(),
            max_duration_hns: (target_secs + KEYFRAME_HEADROOM_SECS) as i64 * HNS_PER_SEC,
            total_bytes: 0,
        }
    }

    pub fn set_target_secs(&mut self, target_secs: u64) {
        self.max_duration_hns = (target_secs + KEYFRAME_HEADROOM_SECS) as i64 * HNS_PER_SEC;
        self.trim();
    }

    pub fn push_video(&mut self, pkt: EncodedVideoPacket) {
        self.total_bytes += pkt.data.len();
        self.video.push_back(pkt);
        self.trim();
    }

    pub fn push_audio(&mut self, pkt: AudioPcmPacket) {
        self.total_bytes += pkt.data.len() * std::mem::size_of::<i16>();
        self.audio.push_back(pkt);
        self.trim();
    }

    pub fn memory_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn buffered_seconds(&self) -> f64 {
        let (Some(first), Some(last)) = (self.video.front(), self.video.back()) else {
            return 0.0;
        };
        ((last.pts_hns - first.pts_hns).max(0) as f64) / (HNS_PER_SEC as f64)
    }

    pub fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
        self.total_bytes = 0;
    }

    /// Snapshot the last `duration_secs` starting from the nearest preceding IDR keyframe,
    /// with all video & audio timestamps rebased to start at 0.
    pub fn snapshot_last(
        &self,
        duration_secs: u64,
    ) -> Option<(Vec<EncodedVideoPacket>, Vec<AudioPcmPacket>, f64)> {
        let last_video = self.video.back()?;
        let latest_pts = last_video.pts_hns;
        let target_start = latest_pts - (duration_secs as i64 * HNS_PER_SEC);

        // Find the latest keyframe at or before `target_start`.
        // If the buffer hasn't filled yet, fall back to the earliest available keyframe.
        let mut start_idx: Option<usize> = None;
        for (i, pkt) in self.video.iter().enumerate() {
            if pkt.is_keyframe {
                if pkt.pts_hns <= target_start {
                    start_idx = Some(i);
                } else if start_idx.is_none() {
                    start_idx = Some(i);
                    break;
                } else {
                    break;
                }
            }
        }

        let start_idx = start_idx?;
        let base_pts = self.video[start_idx].pts_hns;

        let mut out_video = Vec::with_capacity(self.video.len() - start_idx);
        for pkt in self.video.iter().skip(start_idx) {
            out_video.push(EncodedVideoPacket {
                data: pkt.data.clone(),
                pts_hns: (pkt.pts_hns - base_pts).max(0),
                duration_hns: pkt.duration_hns,
                is_keyframe: pkt.is_keyframe,
            });
        }

        if out_video.is_empty() {
            return None;
        }

        let mut out_audio = Vec::with_capacity(self.audio.len());
        for pkt in self.audio.iter() {
            if pkt.pts_hns + pkt.duration_hns >= base_pts {
                out_audio.push(AudioPcmPacket {
                    data: pkt.data.clone(),
                    pts_hns: (pkt.pts_hns - base_pts).max(0),
                    duration_hns: pkt.duration_hns,
                });
            }
        }

        let actual_secs = out_video
            .last()
            .map(|p| (p.pts_hns + p.duration_hns) as f64 / HNS_PER_SEC as f64)
            .unwrap_or(0.0);

        Some((out_video, out_audio, actual_secs))
    }

    fn trim(&mut self) {
        let Some(latest_pts) = self.video.back().map(|p| p.pts_hns) else {
            return;
        };
        let cutoff = latest_pts - self.max_duration_hns;

        // Keep at least one keyframe at or before cutoff so snapshots always start cleanly.
        let mut drop_until: Option<usize> = None;
        for (i, pkt) in self.video.iter().enumerate() {
            if pkt.is_keyframe && pkt.pts_hns <= cutoff {
                drop_until = Some(i);
            } else if pkt.pts_hns > cutoff {
                break;
            }
        }

        if let Some(count) = drop_until {
            for _ in 0..count {
                if let Some(removed) = self.video.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
                }
            }
        }

        // Trim audio older than the oldest retained video frame.
        if let Some(first_video_pts) = self.video.front().map(|p| p.pts_hns) {
            while let Some(front_audio) = self.audio.front() {
                if front_audio.pts_hns + front_audio.duration_hns < first_video_pts {
                    if let Some(removed) = self.audio.pop_front() {
                        self.total_bytes = self
                            .total_bytes
                            .saturating_sub(removed.data.len() * std::mem::size_of::<i16>());
                    }
                } else {
                    break;
                }
            }
        }
    }
}
