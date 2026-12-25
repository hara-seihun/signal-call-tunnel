//! State and helpers for Signal SFU group calls.
//!
//! Group audio is mixed server-side by Signal's SFU and flows over the same
//! audio backend as 1:1 calls. Remote participant metadata (membership, latest
//! speaker, empty-room detection) is tracked here and reported to the parent
//! process over the control channel.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ringrtc::core::group_call::RemoteDeviceState;

/// Sentinel indicating no focused remote participant.
const NO_FOCUS: u32 = u32::MAX;

static IS_GROUP: AtomicBool = AtomicBool::new(false);
static JOIN_REQUESTED: AtomicBool = AtomicBool::new(false);
static IS_JOINED: AtomicBool = AtomicBool::new(false);
static EVER_HAD_REMOTE: AtomicBool = AtomicBool::new(false);
static REMOTE_READY: AtomicBool = AtomicBool::new(false);
static ALONE: AtomicBool = AtomicBool::new(false);
static FOCUS_DEMUX: AtomicU32 = AtomicU32::new(NO_FOCUS);
static VIDEO_WANTED: Mutex<Option<Vec<u32>>> = Mutex::new(None);

/// Snapshot of current group call participants suitable for control events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantsSnapshot {
    pub people: Vec<String>,
    pub speaker: Option<String>,
    pub camera: Option<String>,
}

/// Mark this tunnel instance as running an SFU group call.
pub fn mark_group_mode() {
    IS_GROUP.store(true, Ordering::SeqCst);
    ALONE.store(false, Ordering::SeqCst);
    JOIN_REQUESTED.store(false, Ordering::SeqCst);
    IS_JOINED.store(false, Ordering::SeqCst);
    EVER_HAD_REMOTE.store(false, Ordering::SeqCst);
    REMOTE_READY.store(false, Ordering::SeqCst);
    FOCUS_DEMUX.store(NO_FOCUS, Ordering::SeqCst);
    *VIDEO_WANTED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn is_group() -> bool {
    IS_GROUP.load(Ordering::SeqCst)
}

/// Record that `join()` was requested on the group call client.
pub fn mark_join_requested() {
    JOIN_REQUESTED.store(true, Ordering::SeqCst);
}

pub fn join_requested() -> bool {
    JOIN_REQUESTED.load(Ordering::SeqCst)
}

/// Track whether the SFU reports us as joined (used for auto-leave when empty).
pub fn set_joined(joined: bool) {
    IS_JOINED.store(joined, Ordering::SeqCst);
    if !joined {
        ALONE.store(false, Ordering::SeqCst);
    }
}

pub fn is_joined() -> bool {
    IS_JOINED.load(Ordering::SeqCst)
}

/// True once at least one remote participant has completed media key exchange.
pub fn has_ready_remote() -> bool {
    REMOTE_READY.load(Ordering::SeqCst)
}

/// True once the SFU reports zero other participants after at least one remote joined.
pub fn is_alone() -> bool {
    IS_JOINED.load(Ordering::SeqCst)
        && EVER_HAD_REMOTE.load(Ordering::SeqCst)
        && ALONE.load(Ordering::SeqCst)
}

/// Drain the latest SFU video-subscription change, if any.
pub fn take_video_wanted() -> Option<Vec<u32>> {
    VIDEO_WANTED.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Format a 16-byte Signal ACI/UUID as a canonical lowercase hyphenated UUID.
pub fn format_uuid(user_id: &[u8]) -> String {
    let hex: String = user_id.iter().map(|b| format!("{:02x}", b)).collect();
    if hex.len() != 32 {
        return hex;
    }
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// Pick the participant to focus: most recent speaker, or earliest joined.
fn pick_focus(devices: &[RemoteDeviceState]) -> Option<&RemoteDeviceState> {
    devices
        .iter()
        .filter(|d| d.speaker_time.is_some())
        .max_by_key(|d| d.speaker_time)
        .or_else(|| devices.iter().min_by_key(|d| (d.added_time, d.demux_id)))
}

/// Update tracked group call participants from a RingRTC SFU update.
pub fn on_devices_changed(devices: &[RemoteDeviceState]) -> ParticipantsSnapshot {
    let focused = pick_focus(devices);
    let next_demux = focused.map(|d| d.demux_id).unwrap_or(NO_FOCUS);
    let prev_demux = FOCUS_DEMUX.swap(next_demux, Ordering::SeqCst);
    if prev_demux != next_demux {
        let wanted = focused.map(|d| vec![d.demux_id]).unwrap_or_default();
        *VIDEO_WANTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(wanted);
    }

    if !devices.is_empty() {
        EVER_HAD_REMOTE.store(true, Ordering::SeqCst);
    }
    REMOTE_READY.store(devices.iter().any(|d| d.media_keys_received), Ordering::SeqCst);
    ALONE.store(devices.is_empty(), Ordering::SeqCst);

    let mut people: Vec<String> = devices.iter().map(|d| format_uuid(&d.user_id)).collect();
    people.sort();
    people.dedup();

    let speaker = devices
        .iter()
        .filter(|d| d.speaker_time.is_some())
        .max_by_key(|d| d.speaker_time)
        .map(|d| format_uuid(&d.user_id));

    let camera = focused.map(|d| format_uuid(&d.user_id));

    ParticipantsSnapshot {
        people,
        speaker,
        camera,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_uuid_canonical_16_bytes() {
        let bytes = [
            0x70, 0xfa, 0x93, 0xa6, 0xa3, 0xab, 0x4e, 0x0e,
            0xab, 0x20, 0xff, 0xb4, 0x04, 0xd6, 0xc6, 0x6a,
        ];
        assert_eq!(format_uuid(&bytes), "70fa93a6-a3ab-4e0e-ab20-ffb404d6c66a");
    }

    #[test]
    fn format_uuid_non_16_bytes_hex_fallback() {
        assert_eq!(format_uuid(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
    }
}
