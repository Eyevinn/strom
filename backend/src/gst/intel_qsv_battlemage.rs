//! Prefer Intel Quick Sync over VA-API for H.264 on Battlemage under Linux
//! (#1719).
//!
//! On Battlemage the iHD driver gives `vah264enc` a wrong chroma offset when
//! the height is not a multiple of 32, so 720p comes out with wrong colours and
//! nothing is logged (intel/media-driver#2120). `qsvh264enc` encodes it
//! correctly, but GStreamer registers it at rank NONE on Linux, which the Video
//! Encoder block reads as disabled.
//!
//! No fixed iHD release is known. Remove this, or gate it on the driver
//! version, once intel/media-driver#2120 is fixed.
//!
//! As with the #1163 list in [`super::intel_qsv`], [`BATTLEMAGE_DEVICES`] and
//! the codec cover what the bug is reported on. Other GPUs, H.265 and AV1 are
//! added when someone reports them.

use super::intel_qsv::{parse_qsv_mode, QsvMode, QSV_ENV};
use gstreamer::prelude::*;
use std::path::Path;

/// The encoder that is promoted: the first Quick Sync device's H.264 encoder.
const H264_ENCODER: &str = "qsvh264enc";

/// GStreamer's own variable for feature ranks.
const FEATURE_RANK_ENV: &str = "GST_PLUGIN_FEATURE_RANK";

/// Where Linux lists the display adapters.
const SYSFS_DRM: &str = "/sys/class/drm";

/// PCI vendor id of Intel.
const INTEL_VENDOR: u32 = 0x8086;

/// PCI device ids of the Intel Battlemage GPUs. From the Linux kernel's
/// `include/drm/intel/pciids.h`: `INTEL_BMG_IDS`, which includes
/// `INTEL_BMG_G21_IDS`.
#[rustfmt::skip]
pub const BATTLEMAGE_DEVICES: [u32; 13] = [
    // INTEL_BMG_G21_IDS
    0xE202, 0xE209, 0xE20B, 0xE20C, 0xE20D, 0xE210, 0xE211, 0xE212, 0xE216,
    // The rest of INTEL_BMG_IDS
    0xE220, 0xE221, 0xE222, 0xE223,
];

/// Whether `qsvh264enc` is to be promoted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Promotion {
    /// Not Linux, or no Battlemage adapter.
    NotApplicable,
    /// Raise it from rank NONE.
    Promote,
    /// `GST_PLUGIN_FEATURE_RANK` names it: the user's rank stands.
    SkippedUserRank,
    /// `STROM_QSV=off` blocks the whole `qsv` plugin.
    SkippedQsvOff,
}

/// The decision, from the platform, the Intel adapters' PCI device ids, the
/// value of `GST_PLUGIN_FEATURE_RANK` and the `STROM_QSV` mode.
///
/// The variable is read, not only the rank: rank NONE alone cannot tell
/// GStreamer's default from a user who disabled the encoder.
pub fn h264_promotion(
    linux: bool,
    intel_devices: &[u32],
    feature_rank: Option<&str>,
    qsv_mode: QsvMode,
) -> Promotion {
    if !linux || battlemage_device(intel_devices).is_none() {
        Promotion::NotApplicable
    } else if qsv_mode == QsvMode::Off {
        Promotion::SkippedQsvOff
    } else if feature_rank.is_some_and(|ranks| names_feature(ranks, H264_ENCODER)) {
        Promotion::SkippedUserRank
    } else {
        Promotion::Promote
    }
}

/// The rank to give `qsvh264enc`, now at `current`. `None` leaves it as it is.
///
/// PRIMARY + 1 also beats `vah264enc` where rank alone decides, such as in
/// `webrtcsink`.
pub fn promoted_rank(promotion: Promotion, current: gstreamer::Rank) -> Option<gstreamer::Rank> {
    (promotion == Promotion::Promote && current == gstreamer::Rank::NONE)
        .then(|| gstreamer::Rank::PRIMARY + 1)
}

fn battlemage_device(intel_devices: &[u32]) -> Option<u32> {
    intel_devices
        .iter()
        .copied()
        .find(|id| BATTLEMAGE_DEVICES.contains(id))
}

/// Whether a `GST_PLUGIN_FEATURE_RANK` value (`name:rank,name:rank`) names
/// `feature`.
fn names_feature(ranks: &str, feature: &str) -> bool {
    ranks
        .split(',')
        .any(|entry| entry.split(':').next().map(str::trim) == Some(feature))
}

/// A PCI id as sysfs writes it, such as `0x8086` and a newline.
fn parse_sysfs_id(text: &str) -> Option<u32> {
    u32::from_str_radix(text.trim().strip_prefix("0x")?, 16).ok()
}

/// The PCI device ids of the Intel adapters under `drm` (`/sys/class/drm`).
/// Entries without PCI ids, such as connectors, are passed over. An adapter is
/// listed once, although it has both a card and a render node.
fn intel_device_ids(drm: &Path) -> Vec<u32> {
    let entries = match std::fs::read_dir(drm) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!("Could not list {}: {}", drm.display(), error);
            return Vec::new();
        }
    };
    let read_id = |path: &Path| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| parse_sysfs_id(&text))
    };
    let mut ids: Vec<u32> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let device = entry.path().join("device");
            if read_id(&device.join("vendor")) != Some(INTEL_VENDOR) {
                return None;
            }
            read_id(&device.join("device"))
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Raise `qsvh264enc` from rank NONE on a Linux host with a Battlemage GPU,
/// unless the user ranked it or set `STROM_QSV=off`.
///
/// Call after `gst::init()`, before `demote_qsv_plugin()` (so that
/// `STROM_QSV=off` has the last word) and before `register_static_plugins()`:
/// `webrtcsink` reads encoder ranks when it registers.
pub fn promote_qsv_h264_on_battlemage() {
    let linux = cfg!(target_os = "linux");
    let devices = if linux {
        intel_device_ids(Path::new(SYSFS_DRM))
    } else {
        Vec::new()
    };
    let feature_rank = std::env::var(FEATURE_RANK_ENV).ok();
    // An invalid value is warned about by `demote_qsv_plugin`.
    let mode = parse_qsv_mode(std::env::var(QSV_ENV).ok().as_deref()).unwrap_or(QsvMode::Auto);
    let promotion = h264_promotion(linux, &devices, feature_rank.as_deref(), mode);
    match promotion {
        Promotion::NotApplicable => {}
        Promotion::SkippedUserRank => tracing::info!(
            "Intel Battlemage: not promoting {}, {} sets its rank",
            H264_ENCODER,
            FEATURE_RANK_ENV
        ),
        Promotion::SkippedQsvOff => tracing::info!(
            "Intel Battlemage: not promoting {}, {}=off",
            H264_ENCODER,
            QSV_ENV
        ),
        Promotion::Promote => {
            let Some(factory) = gstreamer::ElementFactory::find(H264_ENCODER) else {
                tracing::debug!("Intel Battlemage: {} is not registered", H264_ENCODER);
                return;
            };
            let Some(rank) = promoted_rank(promotion, factory.rank()) else {
                return;
            };
            factory.set_rank(rank);
            tracing::info!(
                "Intel Battlemage (0x{:04X}): promoted {} to rank {:?}, since vah264enc gives \
                 wrong colours at 720p (intel/media-driver#2120)",
                battlemage_device(&devices).unwrap_or_default(),
                H264_ENCODER,
                rank
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::h264_promotion as decide;
    use super::*;

    /// Arc Pro B60, the GPU of the #1719 report.
    const B60: u32 = 0xE211;
    /// Arc A770 (Alchemist).
    const A770: u32 = 0x56A0;

    #[test]
    fn battlemage_on_linux_promotes() {
        for mode in [QsvMode::Auto, QsvMode::On] {
            assert_eq!(decide(true, &[B60], None, mode), Promotion::Promote);
        }
        // Beside another Intel GPU, and the B50 and B70.
        for devices in [&[0xA780, B60][..], &[0xE212], &[0xE223]] {
            assert_eq!(
                decide(true, devices, None, QsvMode::Auto),
                Promotion::Promote,
                "{devices:X?}"
            );
        }
    }

    #[test]
    fn other_or_no_intel_adapter_does_not_promote() {
        // Alchemist, Raptor Lake, Lunar Lake, Panther Lake, no Intel adapter
        // (an AMD host lists none), and an id whose low half is Battlemage.
        for devices in [
            &[A770][..],
            &[0xA780],
            &[0x64A0],
            &[0xB080],
            &[],
            &[0x1_E211],
        ] {
            assert_eq!(
                decide(true, devices, None, QsvMode::Auto),
                Promotion::NotApplicable,
                "{devices:X?}"
            );
        }
    }

    #[test]
    fn other_platforms_do_not_promote() {
        assert_eq!(
            decide(false, &[B60], None, QsvMode::Auto),
            Promotion::NotApplicable
        );
    }

    #[test]
    fn a_rank_the_user_set_is_left_alone() {
        for ranks in [
            "qsvh264enc:0",
            "qsvh264enc:300",
            "vah264enc:0, qsvh264enc:NONE",
        ] {
            assert_eq!(
                decide(true, &[B60], Some(ranks), QsvMode::Auto),
                Promotion::SkippedUserRank,
                "{ranks}"
            );
        }
        // Other features, the second device's encoder included.
        for ranks in ["", "vah264enc:0", "qsvh265enc:0,qsvh264device1enc:0"] {
            assert_eq!(
                decide(true, &[B60], Some(ranks), QsvMode::Auto),
                Promotion::Promote,
                "{ranks}"
            );
        }
    }

    #[test]
    fn strom_qsv_off_does_not_promote() {
        assert_eq!(
            decide(true, &[B60], None, QsvMode::Off),
            Promotion::SkippedQsvOff
        );
    }

    #[test]
    fn only_rank_none_is_raised_to_primary_plus_one() {
        assert_eq!(
            promoted_rank(Promotion::Promote, gstreamer::Rank::NONE),
            Some(gstreamer::Rank::PRIMARY + 1)
        );
        assert_eq!(
            promoted_rank(Promotion::Promote, gstreamer::Rank::MARGINAL),
            None
        );
        for promotion in [
            Promotion::NotApplicable,
            Promotion::SkippedUserRank,
            Promotion::SkippedQsvOff,
        ] {
            assert_eq!(promoted_rank(promotion, gstreamer::Rank::NONE), None);
        }
    }

    #[test]
    fn sysfs_ids_are_parsed() {
        assert_eq!(parse_sysfs_id("0x8086\n"), Some(0x8086));
        assert_eq!(parse_sysfs_id("0xe211\n"), Some(B60));
        for text in ["", "\n", "8086", "0x", "0xzz"] {
            assert_eq!(parse_sysfs_id(text), None, "{text:?}");
        }
    }

    #[test]
    fn sysfs_scan_lists_each_intel_adapter_once() {
        let drm = tempfile::tempdir().expect("temp dir");
        let add = |entry: &str, vendor: &str, device: &str| {
            let dir = drm.path().join(entry).join("device");
            std::fs::create_dir_all(&dir).expect("create entry");
            std::fs::write(dir.join("vendor"), vendor).expect("write vendor");
            std::fs::write(dir.join("device"), device).expect("write device");
        };
        add("card0", "0x8086\n", "0xe211\n");
        add("renderD128", "0x8086\n", "0xe211\n");
        add("card1", "0x1002\n", "0x744c\n");
        add("card2", "0x8086\n", "0x56a0\n");
        // A connector has no PCI ids.
        std::fs::create_dir_all(drm.path().join("card0-DP-1")).expect("create connector");

        assert_eq!(intel_device_ids(drm.path()), vec![A770, B60]);
        assert!(intel_device_ids(&drm.path().join("missing")).is_empty());
    }
}
