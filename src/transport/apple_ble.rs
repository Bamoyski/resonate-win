//! Apple AirPods BLE proximity-pairing advertisements (read-only).
//!
//! AirPods broadcast their model, per-bud/case battery (in 10 % steps),
//! charging flags and in-ear state in Apple's BLE "proximity pairing" message:
//! manufacturer data under company id `0x004C`, TLV type `0x07`, length `0x19`.
//! Only the first 9 payload bytes are cleartext (the 16-byte tail is encrypted
//! and ignored). This needs no AAP connection and works on stock Windows.
//!
//! Layout of the 27-byte message (type/length included), from public Apple
//! Continuity research:
//! ```text
//! [0] 0x07  type           [1] 0x19 length          [2] 0x01 paired mode
//! [3..4] model id (LE, matches the Windows Bluetooth PID, e.g. 0x2027 = AirPods Pro 3)
//! [5] status: 0x20 sender is left bud, 0x40 sender in case, 0x04 both in case,
//!     0x10 one pod in case, 0x02 sender in ear, 0x08 other bud in ear
//! [6] low nibble = sender/primary battery, high nibble = other/secondary
//!     (single-battery models: low nibble only)
//! [7] low nibble = case battery; high nibble flags: 0x1 sender charging,
//!     0x2 other bud charging, 0x4 case charging
//! [8] lid: bits 0-2 open counter, bit 3 set = lid shut
//! ```
//! Battery nibbles: `0..=10` means 0..100 %; `15` (and `11..=14`) means unknown.

use std::time::Duration;

use bluest::Adapter;
use futures::StreamExt;

pub const APPLE_COMPANY_ID: u16 = 0x004C;
const PROXIMITY_TYPE: u8 = 0x07;
const PROXIMITY_LEN: u8 = 0x19;

/// One decoded Apple proximity-pairing advertisement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppleProximity {
    pub model_id: u16,
    /// Battery percent, or `-1` when unknown/not applicable.
    pub left: i32,
    pub right: i32,
    pub case: i32,
    pub left_charging: bool,
    pub right_charging: bool,
    pub case_charging: bool,
    pub left_in_ear: bool,
    pub right_in_ear: bool,
    pub lid_open: Option<bool>,
    pub rssi: Option<i16>,
    pub single_battery: bool,
}

/// Marketing name for an Apple proximity model id (Bluetooth PID).
pub fn model_name(model_id: u16) -> Option<&'static str> {
    Some(match model_id {
        0x2002 => "AirPods",
        0x200F => "AirPods (2nd generation)",
        0x2013 => "AirPods (3rd generation)",
        0x2019 => "AirPods 4",
        0x201B => "AirPods 4 (ANC)",
        0x200E => "AirPods Pro",
        0x2014 => "AirPods Pro (2nd generation)",
        0x2024 => "AirPods Pro (2nd generation, USB-C)",
        0x2027 => "AirPods Pro 3",
        0x200A => "AirPods Max",
        0x201F => "AirPods Max (USB-C)",
        _ => return None,
    })
}

/// Headphone-style Apple products that report a single battery nibble.
fn is_single_battery_model(model_id: u16) -> bool {
    matches!(
        model_id,
        0x200A
            | 0x201F
            | 0x202D
            | 0x2003
            | 0x2005
            | 0x2006
            | 0x2009
            | 0x200C
            | 0x200D
            | 0x2010
            | 0x2017
            | 0x2025
    )
}

/// Returns true for a model id that is a known Apple audio product (AirPods or
/// Beats) rather than some other Apple accessory that also sends BLE beacons.
fn is_audio_model(model_id: u16) -> bool {
    model_name(model_id).is_some() || is_single_battery_model(model_id)
}

fn level(nibble: u8) -> i32 {
    if nibble <= 10 { nibble as i32 * 10 } else { -1 }
}

/// Parses Apple's manufacturer data (company id stripped; may contain several TLVs).
pub fn parse_proximity(data: &[u8], rssi: Option<i16>) -> Option<AppleProximity> {
    let mut i = 0usize;
    while i + 2 <= data.len() {
        let kind = data[i];
        let len = data[i + 1] as usize;
        let end = i + 2 + len;
        if end > data.len() {
            return None;
        }
        if kind == PROXIMITY_TYPE && len == PROXIMITY_LEN as usize {
            let p = &data[i..end];
            if p.get(2) == Some(&0x01) {
                return parse_payload(p, rssi);
            }
        }
        i = end;
    }
    None
}

fn parse_payload(p: &[u8], rssi: Option<i16>) -> Option<AppleProximity> {
    if p.len() < 11 {
        return None;
    }
    let model_id = u16::from_le_bytes([p[3], p[4]]);
    let single = is_single_battery_model(model_id);
    let status = p[5];
    let pods = p[6];
    let charging = p[7];
    let low = pods & 0x0F;
    let high = pods >> 4;
    let flags = charging >> 4;
    let case = level(charging & 0x0F);

    let sender_in_ear = status & 0x02 != 0;
    let other_in_ear = status & 0x08 != 0;
    // Bit 5 set: the advertising (sender) bud is the left one.
    let sender_is_left = status & 0x20 != 0;

    let (left, right, left_charging, right_charging, left_in_ear, right_in_ear) = if single {
        (level(low), -1, flags & 0x01 != 0, false, false, false)
    } else if sender_is_left {
        (level(low), level(high), flags & 0x01 != 0, flags & 0x02 != 0, sender_in_ear, other_in_ear)
    } else {
        (level(high), level(low), flags & 0x02 != 0, flags & 0x01 != 0, other_in_ear, sender_in_ear)
    };

    let pod_in_case = status & 0x04 != 0 || status & 0x40 != 0 || status & 0x10 != 0;
    let lid_open = if pod_in_case { Some(p[8] & 0x08 == 0) } else { None };

    Some(AppleProximity {
        model_id,
        left,
        right,
        case,
        left_charging,
        right_charging,
        case_charging: flags & 0x04 != 0,
        left_in_ear,
        right_in_ear,
        lid_open,
        rssi,
        single_battery: single,
    })
}

/// Picks the best sample for the paired AirPods: matching the known model id
/// when we have one (so a neighbour's AirPods cannot win), otherwise the
/// strongest signal among known Apple audio models.
pub fn best_for(samples: &[AppleProximity], model_id: Option<u16>) -> Option<AppleProximity> {
    let mut candidates: Vec<AppleProximity> = samples
        .iter()
        .copied()
        .filter(|p| match model_id {
            Some(id) => p.model_id == id,
            None => is_audio_model(p.model_id),
        })
        .collect();
    if candidates.is_empty() && model_id.is_some() {
        // The paired pid was not seen (or stale); fall back to any known model.
        candidates = samples.iter().copied().filter(|p| is_audio_model(p.model_id)).collect();
    }
    candidates.into_iter().max_by_key(|p| p.rssi.unwrap_or(i16::MIN))
}

/// Scans BLE for `timeout` and returns Apple proximity-pairing samples.
/// Never fails: an unavailable adapter or a scan error yields an empty list.
pub async fn scan_proximity(timeout: Duration) -> Vec<AppleProximity> {
    let Some(adapter) = Adapter::default().await else {
        return Vec::new();
    };
    if tokio::time::timeout(Duration::from_secs(3), adapter.wait_available())
        .await
        .map_err(|_| ())
        .and_then(|r| r.map_err(|_| ()))
        .is_err()
    {
        return Vec::new();
    }
    let Ok(mut ads) = adapter.scan(&[]).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, ads.next()).await {
            Ok(Some(adv)) => {
                let Some(mfr) = adv.adv_data.manufacturer_data.as_ref() else {
                    continue;
                };
                if mfr.company_id != APPLE_COMPANY_ID {
                    continue;
                }
                if let Some(p) = parse_proximity(&mfr.data, adv.rssi) {
                    out.push(p);
                }
            }
            _ => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real capture from AirPods Pro 3 (connected to Windows over Classic A2DP):
    // model 0x2027, status 0x0B (both buds in ear), pods 0x77, charge/case 0x8F
    // (case unknown), lid byte 0x10, colour 0x00.
    const SAMPLE: [u8; 27] = [
        0x07, 0x19, 0x01, 0x27, 0x20, 0x0B, 0x77, 0x8F, 0x10, 0x00, 0x05, 0x3F, 0x76, 0xB3, 0x0A,
        0x7C, 0x65, 0x69, 0x22, 0x2A, 0x7D, 0xF6, 0xC2, 0x16, 0x8E, 0x88, 0x4C,
    ];

    #[test]
    fn parses_airpods_pro_3_sample() {
        let p = parse_proximity(&SAMPLE, Some(-44)).unwrap();
        assert_eq!(p.model_id, 0x2027);
        assert_eq!(model_name(p.model_id), Some("AirPods Pro 3"));
        assert_eq!(p.left, 70);
        assert_eq!(p.right, 70);
        assert_eq!(p.case, -1); // 0xF = unknown
        assert!(p.left_in_ear && p.right_in_ear);
        assert!(!p.left_charging && !p.right_charging && !p.case_charging);
        assert_eq!(p.rssi, Some(-44));
        assert!(!p.single_battery);
    }

    #[test]
    fn sender_side_and_charging_flags_flip() {
        // status 0x20: sender is the left bud; low nibble belongs to left.
        // pods 0x9A -> left 100 %, right 90 %; flags 0x5 -> left charging + case charging.
        let mut d = SAMPLE;
        d[5] = 0x20;
        d[6] = 0x9A;
        d[7] = 0x5A; // case 100 %, flags 0x5: sender charging + case charging
        let p = parse_proximity(&d, None).unwrap();
        assert_eq!((p.left, p.right, p.case), (100, 90, 100));
        assert!(p.left_charging && !p.right_charging && p.case_charging);
        // status 0x00: sender is the right bud; low nibble belongs to right.
        // pods 0xA9 -> left 100 %, right 90 %; flag 0x1: sender (right) charging.
        d[5] = 0x00;
        d[6] = 0xA9;
        d[7] = 0x10;
        let p = parse_proximity(&d, None).unwrap();
        assert_eq!((p.left, p.right), (100, 90));
        assert!(p.right_charging && !p.left_charging);
    }

    #[test]
    fn rejects_non_proximity_and_pairing_mode() {
        // Other Apple continuity message type.
        assert!(parse_proximity(&[0x10, 0x06, 0x71, 0x1D, 0xA5, 0x8E, 0x52, 0x28], None).is_none());
        // Pairing mode (not paired) uses a different layout.
        let mut d = SAMPLE;
        d[2] = 0x00;
        assert!(parse_proximity(&d, None).is_none());
        assert!(parse_proximity(&[], None).is_none());
        assert!(parse_proximity(&SAMPLE[..20], None).is_none());
    }

    #[test]
    fn best_for_prefers_paired_model_then_rssi() {
        let a = parse_proximity(&SAMPLE, Some(-80)).unwrap();
        let b = parse_proximity(&SAMPLE, Some(-45)).unwrap();
        assert_eq!(best_for(&[a, b], Some(0x2027)).unwrap().rssi, Some(-45));
        // Unknown model: strongest known audio model wins, and when the paired
        // model is absent we still fall back to a known audio model.
        let other = AppleProximity { model_id: 0x2014, ..b };
        assert_eq!(best_for(&[a, other], None).unwrap().model_id, 0x2014);
        assert_eq!(best_for(&[other], Some(0x2027)).unwrap().model_id, 0x2014);
        assert!(best_for(&[], None).is_none());
        // Non-audio continuity beacons are ignored.
        let junk = AppleProximity { model_id: 0x1234, ..b };
        assert!(best_for(&[junk], None).is_none());
    }
}
