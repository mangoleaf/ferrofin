//! Where a transcode runs: which node can run its encoder and has room.
//!
//! The scheduler is a pure function over the cluster's snapshot
//! ([`order_candidates`]): no database, no ffmpeg, so a CI machine without a
//! GPU tests it with scripted capability sets. It implements
//! `docs/investigations/postgres-transcode-design.md` section 6.4 (DT-04):
//!
//! 1. **Hard filter.** Only a `serving` node whose presence is valid, that can
//!    run the encoder this job needs, and that has a free slot, is a
//!    candidate. The encoder is the planner's own choice ([`video_encoder`])
//!    over the node's probed encoder list, so a node is never chosen for a
//!    codec it cannot encode - software included.
//! 2. **Score.** Hardware encoding, free encode slots, free hardware slots,
//!    and the Live TV affinity.
//! 3. **Tie-break.** Score, then least loaded, then instance id: total and
//!    deterministic, so two racing pods compute the same first candidate.
//!
//! [`FfmpegCapabilityProbe`] is the one real [`CapabilityProbe`]: it reads the
//! already-probed ffmpeg. Every other implementation is a test fake (DT-10).

use ferrofin_model::entities::HardwareAccelerationType;
use ferrofin_traits::media_encoding::{
    CapabilityProbe, NodeCapacity, TranscodeCapabilities, TranscodeNeed,
};

use crate::encoding_helper::hw::capabilities::FfmpegCapabilities;
use crate::encoding_helper::hw::encoder::video_encoder;

/// The real probe: the capabilities of the running ffmpeg, read once at boot.
///
/// It only projects [`FfmpegCapabilities`] into the small, storable
/// [`TranscodeCapabilities`]; it runs nothing itself.
#[derive(Debug, Clone, Copy)]
pub struct FfmpegCapabilityProbe<'a> {
    capabilities: &'a FfmpegCapabilities,
    max_jobs: u32,
    max_hw_jobs: u32,
}

impl<'a> FfmpegCapabilityProbe<'a> {
    /// A probe over an already-probed ffmpeg, with the node's slot caps.
    #[must_use]
    pub fn new(capabilities: &'a FfmpegCapabilities, max_jobs: u32, max_hw_jobs: u32) -> Self {
        Self {
            capabilities,
            max_jobs,
            max_hw_jobs,
        }
    }
}

impl CapabilityProbe for FfmpegCapabilityProbe<'_> {
    fn probe(&self) -> TranscodeCapabilities {
        TranscodeCapabilities {
            encoders: self.capabilities.encoder_names().to_vec(),
            hwaccels: self.capabilities.hwaccel_names().to_vec(),
            max_jobs: self.max_jobs,
            max_hw_jobs: self.max_hw_jobs,
        }
    }
}

/// Points for encoding in hardware instead of software.
const HARDWARE_ENCODE_SCORE: i64 = 100;
/// Points per free encode slot.
const FREE_SLOT_SCORE: i64 = 10;
/// Points per free hardware slot.
const FREE_HW_SLOT_SCORE: i64 = 20;
/// Points for being the pod that already owns a live stream (Live TV).
const LIVE_STREAM_AFFINITY: i64 = 1000;
/// Only this many free slots count: beyond it a huge node does not outrank a
/// hardware node, and the score stays small.
const COUNTED_SLOTS: u32 = 10;

/// The accelerators whose encoder chains Ferrofin actually ports (`nvenc`,
/// `vaapi`, `qsv`). A node advertising another one is never placed as
/// hardware: its chain cannot be verified here, so it is treated as software.
fn is_ported(accelerator: HardwareAccelerationType) -> bool {
    matches!(
        accelerator,
        HardwareAccelerationType::nvenc
            | HardwareAccelerationType::vaapi
            | HardwareAccelerationType::qsv
    )
}

/// Whether an encoder name is a hardware one, by ffmpeg's `_vendor` suffix.
/// This is how a QSV-capable N100 is recognised without a "has GPU" flag.
fn is_hardware_encoder(encoder: &str) -> bool {
    ["_qsv", "_vaapi", "_nvenc"]
        .iter()
        .any(|suffix| encoder.ends_with(suffix))
}

/// The ffmpeg view of one node's stored capabilities, for the encoder matrix.
fn ffmpeg_view(capabilities: &TranscodeCapabilities) -> FfmpegCapabilities {
    FfmpegCapabilities::builder()
        .encoders(capabilities.encoders.iter().cloned())
        .hwaccels(capabilities.hwaccels.iter().cloned())
        .build()
}

/// The encoder this node would use for `need`, with the accelerator the node
/// may use: an unported one is downgraded to software.
fn encoder_for(node: &NodeCapacity, need: &TranscodeNeed<'_>) -> String {
    let accelerator = if is_ported(need.hw_type) && need.enable_hardware_encoding {
        need.hw_type
    } else {
        HardwareAccelerationType::none
    };
    video_encoder(
        need.output_codec,
        &ffmpeg_view(&node.capabilities),
        accelerator,
        need.video_type,
        need.enable_hardware_encoding,
    )
}

/// A node's score and load, kept for the ordering.
struct Candidate {
    instance_id: String,
    score: i64,
    active: u32,
}

/// `n` counted slots, capped at [`COUNTED_SLOTS`].
fn counted(n: u32) -> i64 {
    i64::from(n.min(COUNTED_SLOTS))
}

/// Orders the nodes that may run `need`, best first (DT-04).
///
/// Empty means no node can run it: every node is filtered out by role,
/// presence, codec support or capacity, and the job must be refused rather
/// than placed somewhere it cannot encode. A copy/remux needs no encoder, so it
/// is placed on the least loaded node instead of the GPU node.
#[must_use]
pub fn order_candidates(need: &TranscodeNeed<'_>, nodes: &[NodeCapacity]) -> Vec<String> {
    let mut candidates: Vec<Candidate> = Vec::new();
    for node in nodes {
        if node.role != "serving" || !node.presence_valid {
            continue;
        }
        let mut encoder = encoder_for(node, need);
        let mut hardware = is_hardware_encoder(&encoder);
        if need.encodes && hardware {
            // A hardware slot cap that is reached falls back to software on
            // the same node: the job is never refused while the node can run it.
            let hw_cap = node.capabilities.max_hw_jobs;
            if hw_cap > 0 && node.active_hw_jobs >= hw_cap {
                encoder = video_encoder(
                    need.output_codec,
                    &ffmpeg_view(&node.capabilities),
                    HardwareAccelerationType::none,
                    need.video_type,
                    need.enable_hardware_encoding,
                );
                hardware = false;
            }
        }
        if need.encodes {
            if encoder != "copy" && !node.capabilities.supports_encoder(&encoder) {
                continue;
            }
            if node.active_jobs >= node.capabilities.max_jobs {
                continue;
            }
        }
        let free_jobs = node.capabilities.max_jobs.saturating_sub(node.active_jobs);
        let hw_cap = if node.capabilities.max_hw_jobs == 0 {
            node.capabilities.max_jobs
        } else {
            node.capabilities.max_hw_jobs
        };
        let free_hw = hw_cap.saturating_sub(node.active_hw_jobs);
        let mut score = 0;
        if need.encodes && hardware {
            score += HARDWARE_ENCODE_SCORE;
        }
        score += FREE_SLOT_SCORE * counted(free_jobs);
        if need.encodes && hardware {
            score += FREE_HW_SLOT_SCORE * counted(free_hw);
        }
        if need.live_stream_owner == Some(node.instance_id.as_str()) {
            score += LIVE_STREAM_AFFINITY;
        }
        candidates.push(Candidate {
            instance_id: node.instance_id.clone(),
            score,
            active: node.active_jobs,
        });
    }
    // Total and deterministic: score, then the least loaded, then the id.
    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(a.active.cmp(&b.active))
            .then(a.instance_id.cmp(&b.instance_id))
    });
    candidates
        .into_iter()
        .map(|candidate| candidate.instance_id)
        .collect()
}

#[cfg(test)]
mod tests {
    use ferrofin_model::entities::HardwareAccelerationType;
    use ferrofin_traits::media_encoding::{
        CapabilityProbe, NodeCapacity, TranscodeCapabilities, TranscodeNeed,
    };
    use rstest::rstest;

    use super::{FfmpegCapabilityProbe, order_candidates};
    use crate::encoding_helper::hw::capabilities::FfmpegCapabilities;

    /// The injected fake of DT-10: a scripted set, no ffmpeg.
    struct FakeProbe(TranscodeCapabilities);

    impl CapabilityProbe for FakeProbe {
        fn probe(&self) -> TranscodeCapabilities {
            self.0.clone()
        }
    }

    /// One node with `encoders` and the given load.
    fn node(
        id: &str,
        encoders: &[&str],
        max_jobs: u32,
        active: u32,
        active_hw: u32,
    ) -> NodeCapacity {
        NodeCapacity {
            instance_id: id.to_owned(),
            role: "serving".to_owned(),
            presence_valid: true,
            capabilities: TranscodeCapabilities {
                encoders: encoders.iter().map(|e| (*e).to_owned()).collect(),
                hwaccels: vec!["qsv".to_owned(), "vaapi".to_owned()],
                max_jobs,
                max_hw_jobs: 1,
            },
            active_jobs: active,
            active_hw_jobs: active_hw,
        }
    }

    /// A plain H.264 encode.
    fn h264_encode() -> TranscodeNeed<'static> {
        TranscodeNeed {
            output_codec: Some("h264"),
            encodes: true,
            hw_type: HardwareAccelerationType::qsv,
            video_type: None,
            enable_hardware_encoding: true,
            live_stream_owner: None,
        }
    }

    /// DT-04: never a node without the codec, hardware preferred, capacity
    /// honoured, and a total deterministic tie-break.
    #[rstest]
    fn dt_04_placement_orders_candidates() {
        // Codec filter: a node with neither libx264 nor h264_qsv cannot encode.
        let ordered = order_candidates(
            &h264_encode(),
            &[
                node("cannot", &["hevc_qsv"], 4, 0, 0),
                node("can", &["libx264"], 4, 0, 0),
            ],
        );
        assert_eq!(ordered, vec!["can".to_owned()]);

        // Hardware preference: the N100's QSV encoder outranks software.
        let ordered = order_candidates(
            &h264_encode(),
            &[
                node("software", &["libx264"], 4, 0, 0),
                node(
                    "n100",
                    &["h264_qsv", "hevc_qsv", "av1_qsv", "libx264"],
                    4,
                    0,
                    0,
                ),
            ],
        );
        assert_eq!(ordered.first().map(String::as_str), Some("n100"));

        // Capacity: a full node is filtered out, the next runs it.
        let ordered = order_candidates(
            &h264_encode(),
            &[
                node("full", &["h264_qsv", "libx264"], 1, 1, 1),
                node("room", &["libx264"], 1, 0, 0),
            ],
        );
        assert_eq!(ordered, vec!["room".to_owned()]);

        // Tie-break: same score and load orders by instance id, always.
        let tied = [
            node("b", &["libx264"], 4, 0, 0),
            node("a", &["libx264"], 4, 0, 0),
        ];
        assert_eq!(
            order_candidates(&h264_encode(), &tied),
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert_eq!(
            order_candidates(&h264_encode(), &tied),
            order_candidates(&h264_encode(), &tied),
            "same inputs, same order"
        );

        // Least loaded wins over the id when both score and free-slot score tie:
        // both have 3 free slots (score 30), a has 2 active, b has 1 active.
        let ordered = order_candidates(
            &h264_encode(),
            &[
                node("a", &["libx264"], 5, 2, 0),
                node("b", &["libx264"], 4, 1, 0),
            ],
        );
        assert_eq!(ordered.first().map(String::as_str), Some("b"));

        // Hardware cap: when the node's hardware slots are full it falls back
        // to its software encoder instead of being filtered out or over-scored.
        let mut full_hw = node("n100", &["h264_qsv", "libx264"], 4, 1, 1);
        full_hw.capabilities.max_hw_jobs = 1;
        let software = node("slow", &["libx264"], 4, 0, 0);
        let ordered = order_candidates(&h264_encode(), &[full_hw, software]);
        assert_eq!(
            ordered.first().map(String::as_str),
            Some("slow"),
            "the hw-full node falls back to software and scores below the idle software node"
        );
    }

    /// The N100 example of the design: a 4K HEVC -> H.264 encode prefers the
    /// QSV node while it has a slot, and falls to software when it is full.
    #[rstest]
    fn dt_04_the_n100_wins_until_its_slots_are_gone() {
        let need = h264_encode();
        let n100 = node(
            "n100",
            &["h264_qsv", "hevc_qsv", "av1_qsv", "libx264"],
            2,
            0,
            0,
        );
        let software = node("software", &["libx264"], 8, 0, 0);
        assert_eq!(
            order_candidates(&need, &[software.clone(), n100.clone()])
                .first()
                .map(String::as_str),
            Some("n100")
        );

        let mut full_n100 = n100;
        full_n100.active_jobs = 2;
        assert_eq!(
            order_candidates(&need, &[software, full_n100])
                .first()
                .map(String::as_str),
            Some("software"),
            "a full hardware node falls to the next node"
        );
    }

    /// A copy/remux ignores the GPU and free hardware slots: it lands on the
    /// least loaded node, so the N100 is not wasted on remuxes.
    #[rstest]
    fn dt_04_a_copy_ignores_the_gpu() {
        let copy = TranscodeNeed {
            output_codec: Some("copy"),
            encodes: false,
            ..h264_encode()
        };
        let ordered = order_candidates(
            &copy,
            &[
                node("n100", &["h264_qsv", "libx264"], 4, 0, 0),
                node("software", &["libx264"], 4, 1, 0),
                node("idle", &["libx264"], 4, 0, 0),
            ],
        );
        assert_eq!(
            ordered,
            vec!["idle".to_owned(), "n100".to_owned(), "software".to_owned()],
            "least loaded first, then the id - never a hardware bonus"
        );
    }

    /// The Live TV owner is a hard affinity in practice: it outranks even the
    /// hardware bonus.
    #[rstest]
    fn dt_04_the_live_stream_owner_wins() {
        let need = TranscodeNeed {
            live_stream_owner: Some("tuner-pod"),
            ..h264_encode()
        };
        let ordered = order_candidates(
            &need,
            &[
                node("n100", &["h264_qsv", "libx264"], 4, 0, 0),
                node("tuner-pod", &["libx264"], 4, 0, 0),
            ],
        );
        assert_eq!(ordered.first().map(String::as_str), Some("tuner-pod"));
    }

    /// An unported accelerator is never placed as hardware: `amf` falls back
    /// to the software encoder.
    #[rstest]
    fn dt_04_an_unported_accelerator_is_not_hardware() {
        let need = TranscodeNeed {
            hw_type: HardwareAccelerationType::amf,
            ..h264_encode()
        };
        let ordered = order_candidates(
            &need,
            &[
                node("amf", &["h264_amf", "libx264"], 4, 0, 0),
                node("software", &["libx264"], 4, 0, 0),
            ],
        );
        // The amf node is placed as software: no hardware bonus, so the tie on
        // load is broken by the id, and h264_amf is never the chosen encoder.
        assert_eq!(ordered, vec!["amf".to_owned(), "software".to_owned()]);
    }

    /// A draining or expired node is not a candidate.
    #[rstest]
    fn dt_04_only_a_serving_live_node_is_placed() {
        let mut draining = node("draining", &["libx264"], 4, 0, 0);
        draining.role = "draining".to_owned();
        let mut expired = node("expired", &["libx264"], 4, 0, 0);
        expired.presence_valid = false;
        assert!(
            order_candidates(&h264_encode(), &[draining, expired]).is_empty(),
            "no candidate is better than a wrong one"
        );
    }

    /// DT-10: placement sees the injected probe's set, and the real probe is
    /// the projection of the running ffmpeg.
    #[rstest]
    fn dt_10_capabilities_come_from_the_injected_probe() {
        let qsv = FakeProbe(TranscodeCapabilities {
            encoders: vec!["h264_qsv".to_owned(), "libx264".to_owned()],
            hwaccels: vec!["qsv".to_owned()],
            max_jobs: 2,
            max_hw_jobs: 1,
        });
        let software = FakeProbe(TranscodeCapabilities {
            encoders: vec!["libx264".to_owned()],
            hwaccels: Vec::new(),
            max_jobs: 2,
            max_hw_jobs: 0,
        });
        let as_node = |id: &str, probe: &dyn CapabilityProbe| NodeCapacity {
            instance_id: id.to_owned(),
            role: "serving".to_owned(),
            presence_valid: true,
            capabilities: probe.probe(),
            active_jobs: 0,
            active_hw_jobs: 0,
        };
        let nodes = [as_node("software", &software), as_node("qsv", &qsv)];
        assert_eq!(
            order_candidates(&h264_encode(), &nodes)
                .first()
                .map(String::as_str),
            Some("qsv"),
            "the fake's set is what placement sees"
        );

        // The real probe reads the probed ffmpeg, and nothing else.
        let probed = FfmpegCapabilities::builder()
            .encoders(["h264_qsv", "hevc_qsv", "libx264"])
            .hwaccels(["qsv", "vaapi"])
            .build();
        let real = FfmpegCapabilityProbe::new(&probed, 3, 1).probe();
        assert_eq!(real.max_jobs, 3);
        assert_eq!(real.max_hw_jobs, 1);
        assert_eq!(real.encoders, ["h264_qsv", "hevc_qsv", "libx264"]);
        assert_eq!(real.hwaccels, ["qsv", "vaapi"]);
    }
}
