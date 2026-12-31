//! Per-node distributed-transcode metrics (DT-11, design section 11).
//!
//! Thin instrumentation following `docs/conventions/METRICS.md`: `ferrofin_`
//! names, base units, bounded labels only, recorded through the global OTel
//! meter and installed once by the composition root. Per-node values are
//! per-process; the Prometheus target labels (`pod`, `instance`) aggregate
//! them, so no label here carries an instance or output id.
//!
//! Until [`install`] runs (for the whole process when metrics are disabled),
//! every recording function is one `OnceLock` lookup that finds nothing and
//! returns. Observable callbacks read atomics only (rule 7).

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ferrofin_model::entities::HardwareAccelerationType;
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, Meter};

/// Jobs owned by this pod, by `state` (`starting|running|handoff`).
pub const TRANSCODE_JOBS: &str = "ferrofin_transcode_jobs";
/// Job outcomes, by `result` (`started|finished|failed`).
pub const TRANSCODE_JOBS_TOTAL: &str = "ferrofin_transcode_jobs_total";
/// Acquire to first segment, by `placement` and `accelerator`.
pub const TRANSCODE_JOB_START_SECONDS: &str = "ferrofin_transcode_job_start_seconds";
/// Segment close to fenced commit.
pub const TRANSCODE_SEGMENT_PUBLISH_SECONDS: &str = "ferrofin_transcode_segment_publish_seconds";
/// Takeovers by `reason` (`lease_expired|handoff|shutdown`).
pub const TRANSCODE_FAILOVER_TOTAL: &str = "ferrofin_transcode_failover_total";
/// Lease expiry to first new segment.
pub const TRANSCODE_TAKEOVER_GAP_SECONDS: &str = "ferrofin_transcode_takeover_gap_seconds";
/// Zero-row renew/commit (lost fence).
pub const TRANSCODE_LEASE_LOST_TOTAL: &str = "ferrofin_transcode_lease_lost_total";
/// Refusals by `reason` (`no_capable_node|at_capacity|draining|hash_mismatch`).
pub const TRANSCODE_REJECTED_TOTAL: &str = "ferrofin_transcode_rejected_total";
/// Rows assigned but not running.
pub const TRANSCODE_QUEUE_DEPTH: &str = "ferrofin_transcode_queue_depth";
/// 0/1 per pod and `accelerator`.
pub const TRANSCODE_GPU_BUSY: &str = "ferrofin_transcode_gpu_busy";

/// Every metric name this module exposes — what the dashboard lint test checks
/// the Grafana dashboards against.
pub const METRIC_NAMES: &[&str] = &[
    TRANSCODE_JOBS,
    TRANSCODE_JOBS_TOTAL,
    TRANSCODE_JOB_START_SECONDS,
    TRANSCODE_SEGMENT_PUBLISH_SECONDS,
    TRANSCODE_FAILOVER_TOTAL,
    TRANSCODE_TAKEOVER_GAP_SECONDS,
    TRANSCODE_LEASE_LOST_TOTAL,
    TRANSCODE_REJECTED_TOTAL,
    TRANSCODE_QUEUE_DEPTH,
    TRANSCODE_GPU_BUSY,
];

/// The bounded `state` label values.
pub const JOB_STATES: [&str; 3] = ["starting", "running", "handoff"];
/// The bounded `result` label values of [`TRANSCODE_JOBS_TOTAL`].
pub const JOB_RESULTS: [&str; 3] = ["started", "finished", "failed"];
/// The bounded `placement` label values.
pub const PLACEMENTS: [&str; 2] = ["local", "remote"];
/// The bounded `accelerator` label values (ported accelerators, else `none`).
pub const ACCELERATORS: [&str; 4] = ["none", "vaapi", "qsv", "nvenc"];
/// The bounded `reason` label values of [`TRANSCODE_FAILOVER_TOTAL`].
pub const FAILOVER_REASONS: [&str; 3] = ["lease_expired", "handoff", "shutdown"];
/// The bounded `reason` label values of [`TRANSCODE_REJECTED_TOTAL`].
pub const REJECT_REASONS: [&str; 4] = [
    "no_capable_node",
    "at_capacity",
    "draining",
    "hash_mismatch",
];

/// Buckets for `acquire -> first segment`: cold starts are seconds, a 4K
/// software start can take tens of seconds. 1-2.5-5 per decade from 0.25 s.
const START_BUCKETS: [f64; 12] = [
    0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0,
];
/// Buckets for `segment close -> fenced commit`: an RWX fsync/rename is tens of
/// milliseconds, a slow share a second or two.
const PUBLISH_BUCKETS: [f64; 9] = [0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0];
/// Buckets for `lease expiry -> first new segment`: the job lease is 10 s and
/// the failover budget is a couple of segment durations.
const GAP_BUCKETS: [f64; 10] = [0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 40.0, 60.0, 120.0, 300.0];

/// The bounded failover `reason` label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverReason {
    /// A running/starting owner's lease expired (or was reaped as expired).
    LeaseExpired,
    /// A drained row committed `state = handoff`.
    Handoff,
    /// A released row with no prior handoff (shutdown/release).
    Shutdown,
}

impl FailoverReason {
    const ALL: [Self; 3] = [Self::LeaseExpired, Self::Handoff, Self::Shutdown];

    const fn as_str(self) -> &'static str {
        match self {
            Self::LeaseExpired => "lease_expired",
            Self::Handoff => "handoff",
            Self::Shutdown => "shutdown",
        }
    }
}

/// The bounded rejection `reason` label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// Placement found no live candidate with a free slot and encoder.
    NoCapableNode,
    /// Cluster-wide server or per-user admission cap.
    AtCapacity,
    /// The pod is draining and refuses new starts.
    Draining,
    /// The row was written under another output-hash version.
    HashMismatch,
}

impl RejectReason {
    const ALL: [Self; 4] = [
        Self::NoCapableNode,
        Self::AtCapacity,
        Self::Draining,
        Self::HashMismatch,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::NoCapableNode => "no_capable_node",
            Self::AtCapacity => "at_capacity",
            Self::Draining => "draining",
            Self::HashMismatch => "hash_mismatch",
        }
    }
}

/// How a tracked job ended, the `result` label of [`TRANSCODE_JOBS_TOTAL`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobResult {
    /// It ran and ended normally.
    Finished,
    /// It failed before finishing.
    Failed,
}

impl JobResult {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Failed => "failed",
        }
    }

    /// Maps a child's exit status to the `result` label: a clean exit (0) is
    /// `finished`, every non-zero or unknown exit is `failed`.
    #[must_use]
    pub const fn from_exit_code(code: Option<i32>) -> Self {
        match code {
            Some(0) => Self::Finished,
            _ => Self::Failed,
        }
    }
}

/// Which phase a tracked job is in (indices into `GaugeState::job_states`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting = 0,
    Running = 1,
    Handoff = 2,
}

impl Phase {
    const fn index(self) -> usize {
        self as usize
    }
}

/// The map of a hardware acceleration type to the bounded `accelerator` label.
#[must_use]
pub fn accelerator_label(acceleration: HardwareAccelerationType) -> &'static str {
    match acceleration {
        HardwareAccelerationType::vaapi => "vaapi",
        HardwareAccelerationType::qsv => "qsv",
        HardwareAccelerationType::nvenc => "nvenc",
        _ => "none",
    }
}

fn accelerator_index(label: &str) -> usize {
    ACCELERATORS
        .iter()
        .position(|known| *known == label)
        .unwrap_or(0)
}

fn placement_label(remote: bool) -> &'static str {
    if remote { "remote" } else { "local" }
}

/// The observable gauges' atomics; callbacks read these on the scrape path.
#[derive(Default)]
struct GaugeState {
    job_states: [AtomicI64; 3],
    gpu_active: [AtomicI64; 4],
    queue_depth: AtomicI64,
}

/// The transcode instruments, created once per process by [`install`].
pub(crate) struct TranscodeInstruments {
    jobs_total: Counter<u64>,
    start_seconds: Histogram<f64>,
    publish_seconds: Histogram<f64>,
    failover_total: Counter<u64>,
    takeover_gap_seconds: Histogram<f64>,
    lease_lost_total: Counter<u64>,
    rejected_total: Counter<u64>,
    gauges: Arc<GaugeState>,
}

impl TranscodeInstruments {
    pub(crate) fn new(meter: &Meter) -> Self {
        let gauges = Arc::new(GaugeState::default());
        let jobs_total = meter
            .u64_counter(TRANSCODE_JOBS_TOTAL)
            .with_description("Transcode job outcomes, by result.")
            .build();
        let start_seconds = meter
            .f64_histogram(TRANSCODE_JOB_START_SECONDS)
            .with_description(
                "Time from transcode acquire to the first segment, by placement and accelerator.",
            )
            .with_boundaries(START_BUCKETS.to_vec())
            .build();
        let publish_seconds = meter
            .f64_histogram(TRANSCODE_SEGMENT_PUBLISH_SECONDS)
            .with_description("Time from a segment being closed to its fenced commit.")
            .with_boundaries(PUBLISH_BUCKETS.to_vec())
            .build();
        let failover_total = meter
            .u64_counter(TRANSCODE_FAILOVER_TOTAL)
            .with_description("Transcode takeovers, by reason.")
            .build();
        let takeover_gap_seconds = meter
            .f64_histogram(TRANSCODE_TAKEOVER_GAP_SECONDS)
            .with_description("Time from a lease expiry to the first new segment.")
            .with_boundaries(GAP_BUCKETS.to_vec())
            .build();
        let lease_lost_total = meter
            .u64_counter(TRANSCODE_LEASE_LOST_TOTAL)
            .with_description("Transcode ownership fences lost by a zero-row renew or commit.")
            .build();
        let rejected_total = meter
            .u64_counter(TRANSCODE_REJECTED_TOTAL)
            .with_description("Transcode starts refused, by reason.")
            .build();

        let read = Arc::clone(&gauges);
        meter
            .i64_observable_gauge(TRANSCODE_JOBS)
            .with_description("Transcode jobs owned by this pod, by state.")
            .with_callback(move |obs| {
                for (index, state) in JOB_STATES.iter().enumerate() {
                    obs.observe(
                        read.job_states[index].load(Ordering::Relaxed),
                        &[KeyValue::new("state", *state)],
                    );
                }
            })
            .build();
        let read = Arc::clone(&gauges);
        meter
            .i64_observable_gauge(TRANSCODE_QUEUE_DEPTH)
            .with_description("Transcode rows assigned but not running.")
            .with_callback(move |obs| {
                obs.observe(read.queue_depth.load(Ordering::Relaxed), &[]);
            })
            .build();
        let read = Arc::clone(&gauges);
        meter
            .i64_observable_gauge(TRANSCODE_GPU_BUSY)
            .with_description("Whether this pod has an active transcode on each accelerator (0/1).")
            .with_callback(move |obs| {
                for (index, accelerator) in ACCELERATORS.iter().enumerate() {
                    let busy = i64::from(read.gpu_active[index].load(Ordering::Relaxed) > 0);
                    obs.observe(busy, &[KeyValue::new("accelerator", *accelerator)]);
                }
            })
            .build();

        // Seed every counter's bounded label combinations at zero, so a restart
        // does not hide the first event (design section 11).
        for result in JOB_RESULTS {
            jobs_total.add(0, &[KeyValue::new("result", result)]);
        }
        for reason in FailoverReason::ALL {
            failover_total.add(0, &[KeyValue::new("reason", reason.as_str())]);
        }
        for reason in RejectReason::ALL {
            rejected_total.add(0, &[KeyValue::new("reason", reason.as_str())]);
        }
        lease_lost_total.add(0, &[]);

        Self {
            jobs_total,
            start_seconds,
            publish_seconds,
            failover_total,
            takeover_gap_seconds,
            lease_lost_total,
            rejected_total,
            gauges,
        }
    }

    fn job_acquired(&self, accelerator: &'static str) {
        self.jobs_total
            .add(1, &[KeyValue::new("result", "started")]);
        self.gauges.job_states[Phase::Starting.index()].fetch_add(1, Ordering::Relaxed);
        self.gauges.gpu_active[accelerator_index(accelerator)].fetch_add(1, Ordering::Relaxed);
    }

    fn job_transition(&self, from: Phase, to: Phase) {
        self.gauges.job_states[from.index()].fetch_sub(1, Ordering::Relaxed);
        self.gauges.job_states[to.index()].fetch_add(1, Ordering::Relaxed);
    }

    fn job_finished(&self, phase: Phase, accelerator: &'static str, result: JobResult) {
        self.gauges.job_states[phase.index()].fetch_sub(1, Ordering::Relaxed);
        self.gauges.gpu_active[accelerator_index(accelerator)].fetch_sub(1, Ordering::Relaxed);
        self.jobs_total
            .add(1, &[KeyValue::new("result", result.as_str())]);
    }

    fn record_start_seconds(
        &self,
        placement: &'static str,
        accelerator: &'static str,
        seconds: f64,
    ) {
        self.start_seconds.record(
            seconds,
            &[
                KeyValue::new("placement", placement),
                KeyValue::new("accelerator", accelerator),
            ],
        );
    }

    fn record_segment_publish_seconds(&self, seconds: f64) {
        self.publish_seconds.record(seconds, &[]);
    }

    fn record_failover(&self, reason: FailoverReason) {
        self.failover_total
            .add(1, &[KeyValue::new("reason", reason.as_str())]);
    }

    fn record_takeover_gap_seconds(&self, seconds: f64) {
        self.takeover_gap_seconds.record(seconds, &[]);
    }

    fn record_lease_lost(&self) {
        self.lease_lost_total.add(1, &[]);
    }

    fn record_rejected(&self, reason: RejectReason) {
        self.rejected_total
            .add(1, &[KeyValue::new("reason", reason.as_str())]);
    }

    fn set_queue_depth(&self, depth: i64) {
        self.gauges.queue_depth.store(depth, Ordering::Relaxed);
    }
}

/// The process-wide instruments, set once by [`install`].
static INSTRUMENTS: OnceLock<TranscodeInstruments> = OnceLock::new();

/// Creates the transcode instruments on the global meter provider. The
/// composition root calls it once, right after it installs the provider — only
/// when metrics are enabled. A second call is a no-op.
pub fn install() {
    INSTRUMENTS
        .get_or_init(|| TranscodeInstruments::new(&opentelemetry::global::meter("ferrofin")));
}

/// Tracks one job owned by this pod through its gauge phases and records its
/// start/finish outcome. Dropping an unfinished tracker counts the job as
/// failed so a gauge can never leak.
pub struct JobTracker {
    phase: Phase,
    accelerator: &'static str,
    placement: &'static str,
    started_at: Instant,
    takeover_base_ms: Option<i64>,
    takeover_recorded: bool,
    finished: bool,
}

impl JobTracker {
    /// Begins tracking a job acquired by this pod. `placement` is `local` or
    /// `remote` (adopted assignment); `accelerator` is one of [`ACCELERATORS`];
    /// `takeover_base_ms` is the age of the expired lease at acquire time when
    /// this acquisition was a takeover.
    #[must_use]
    pub fn start(
        placement: &'static str,
        accelerator: &'static str,
        takeover_base_ms: Option<i64>,
    ) -> Self {
        if let Some(instruments) = INSTRUMENTS.get() {
            instruments.job_acquired(accelerator);
        }
        Self {
            phase: Phase::Starting,
            accelerator,
            placement,
            started_at: Instant::now(),
            takeover_base_ms,
            takeover_recorded: false,
            finished: false,
        }
    }

    /// The bounded placement label helper for [`JobTracker::start`].
    #[must_use]
    pub fn placement(remote: bool) -> &'static str {
        placement_label(remote)
    }

    /// Anchors the tracker's elapsed clock at the claim time, so a takeover
    /// gap or start latency includes the claim-to-spawn work.
    #[must_use]
    pub fn with_started_at(mut self, started_at: Instant) -> Self {
        self.started_at = started_at;
        self
    }

    /// Moves the job from `starting` to `running` (its process spawned).
    pub fn mark_running(&mut self) {
        if self.phase == Phase::Starting {
            if let Some(instruments) = INSTRUMENTS.get() {
                instruments.job_transition(Phase::Starting, Phase::Running);
            }
            self.phase = Phase::Running;
        }
    }

    /// Moves the job to `handoff` while this pod drains it.
    pub fn mark_handoff(&mut self) {
        if self.phase != Phase::Handoff {
            let from = self.phase;
            if let Some(instruments) = INSTRUMENTS.get() {
                instruments.job_transition(from, Phase::Handoff);
            }
            self.phase = Phase::Handoff;
        }
    }

    /// Records `acquire -> first segment` once the first output exists.
    pub fn record_start(&self, elapsed: Duration) {
        if let Some(instruments) = INSTRUMENTS.get() {
            instruments.record_start_seconds(
                self.placement,
                self.accelerator,
                elapsed.as_secs_f64(),
            );
        }
    }

    /// Records the takeover gap at the first published segment after a
    /// takeover, once per generation.
    pub fn record_first_publish(&mut self) {
        if self.takeover_recorded {
            return;
        }
        let Some(base_ms) = self.takeover_base_ms else {
            return;
        };
        self.takeover_recorded = true;
        if let Some(instruments) = INSTRUMENTS.get() {
            let elapsed_ms =
                i64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(i64::MAX);
            let gap_ms = base_ms.saturating_add(elapsed_ms).max(0);
            #[allow(clippy::cast_precision_loss)]
            instruments.record_takeover_gap_seconds(gap_ms as f64 / 1000.0);
        }
    }

    fn finalize(&mut self, result: JobResult) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(instruments) = INSTRUMENTS.get() {
            instruments.job_finished(self.phase, self.accelerator, result);
        }
    }

    /// Ends tracking with a final outcome.
    pub fn finish(mut self, result: JobResult) {
        self.finalize(result);
    }
}

impl Drop for JobTracker {
    fn drop(&mut self) {
        self.finalize(JobResult::Failed);
    }
}

/// Records a segment publish delay (segment close to fenced commit). A no-op
/// until [`install`].
pub fn record_segment_publish_seconds(seconds: f64) {
    if let Some(instruments) = INSTRUMENTS.get() {
        instruments.record_segment_publish_seconds(seconds);
    }
}

/// Records a takeover. A no-op until [`install`].
pub fn record_failover(reason: FailoverReason) {
    if let Some(instruments) = INSTRUMENTS.get() {
        instruments.record_failover(reason);
    }
}

/// Records a lost ownership fence (zero-row renew/commit). A no-op until
/// [`install`].
pub fn record_lease_lost() {
    if let Some(instruments) = INSTRUMENTS.get() {
        instruments.record_lease_lost();
    }
}

/// Records a refused start. A no-op until [`install`].
pub fn record_rejected(reason: RejectReason) {
    if let Some(instruments) = INSTRUMENTS.get() {
        instruments.record_rejected(reason);
    }
}

/// Updates the assigned-but-not-running queue depth mirror (the sampler owns
/// the database read; callbacks must not query). A no-op until [`install`].
pub fn set_queue_depth(depth: i64) {
    if let Some(instruments) = INSTRUMENTS.get() {
        instruments.set_queue_depth(depth);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

    use super::*;

    fn provider() -> (SdkMeterProvider, InMemoryMetricExporter) {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        (provider, exporter)
    }

    #[derive(Debug, Default)]
    struct Observed {
        names: BTreeSet<String>,
        label_keys: BTreeSet<String>,
        label_values: BTreeSet<(String, String)>,
    }

    fn observe_points(
        out: &mut Observed,
        metric: &opentelemetry_sdk::metrics::data::Metric,
        labels: impl Iterator<Item = Vec<(String, String)>>,
    ) {
        out.names.insert(metric.name().to_owned());
        for labels in labels {
            for (key, value) in labels {
                out.label_keys.insert(key.clone());
                out.label_values.insert((key, value));
            }
        }
    }

    fn labels<'a>(
        attrs: impl Iterator<Item = &'a opentelemetry::KeyValue>,
    ) -> Vec<(String, String)> {
        attrs
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect()
    }

    fn collect(provider: &SdkMeterProvider, exporter: &InMemoryMetricExporter) -> Observed {
        provider.force_flush().expect("flush");
        let finished = exporter.get_finished_metrics().expect("metrics");
        let mut out = Observed::default();
        for scope in finished.last().expect("one export").scope_metrics() {
            for metric in scope.metrics() {
                match metric.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => observe_points(
                        &mut out,
                        metric,
                        sum.data_points().map(|p| labels(p.attributes())),
                    ),
                    AggregatedMetrics::I64(MetricData::Gauge(gauge)) => observe_points(
                        &mut out,
                        metric,
                        gauge.data_points().map(|p| labels(p.attributes())),
                    ),
                    AggregatedMetrics::F64(MetricData::Histogram(histogram)) => observe_points(
                        &mut out,
                        metric,
                        histogram.data_points().map(|p| labels(p.attributes())),
                    ),
                    other => panic!("unexpected metric data for {}: {other:?}", metric.name()),
                }
            }
        }
        out
    }

    #[test]
    fn dt_11_transcode_metrics_render() {
        let (provider, exporter) = provider();
        let instruments = TranscodeInstruments::new(&provider.meter("test"));

        instruments.job_acquired("qsv");
        instruments.job_transition(Phase::Starting, Phase::Running);
        instruments.job_finished(Phase::Running, "qsv", JobResult::Finished);
        instruments.job_acquired("none");
        instruments.job_finished(Phase::Starting, "none", JobResult::Failed);
        instruments.record_start_seconds("local", "qsv", 1.5);
        instruments.record_start_seconds("remote", "none", 4.0);
        instruments.record_segment_publish_seconds(0.12);
        instruments.record_failover(FailoverReason::LeaseExpired);
        instruments.record_takeover_gap_seconds(3.2);
        instruments.record_lease_lost();
        instruments.record_rejected(RejectReason::Draining);
        instruments.set_queue_depth(2);

        let observed = collect(&provider, &exporter);
        assert_eq!(
            observed.names,
            METRIC_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<BTreeSet<_>>()
        );

        let allowed_keys: BTreeSet<&str> =
            ["state", "result", "placement", "accelerator", "reason"]
                .into_iter()
                .collect();
        for key in &observed.label_keys {
            assert!(
                allowed_keys.contains(key.as_str()),
                "unbounded label key {key}"
            );
        }
        let bounded = |key: &str, values: &[&str]| -> bool {
            observed
                .label_values
                .iter()
                .filter(|(k, _)| k == key)
                .all(|(_, value)| values.contains(&value.as_str()))
        };
        assert!(bounded("state", &JOB_STATES));
        assert!(bounded("result", &JOB_RESULTS));
        assert!(bounded("placement", &PLACEMENTS));
        assert!(bounded("accelerator", &ACCELERATORS));
        let reasons: Vec<&str> = FAILOVER_REASONS
            .iter()
            .chain(REJECT_REASONS.iter())
            .copied()
            .collect();
        assert!(bounded("reason", &reasons));
        // No id/instance/path value ever leaks into a label.
        assert!(
            !observed
                .label_values
                .iter()
                .any(|(_, value)| value.contains('/') || value.contains("gen-"))
        );
    }

    #[test]
    fn counters_are_seeded_at_zero_and_gauges_render_all_bounded_values() {
        let (provider, exporter) = provider();
        let _instruments = TranscodeInstruments::new(&provider.meter("test"));
        let observed = collect(&provider, &exporter);
        for result in JOB_RESULTS {
            assert!(
                observed
                    .label_values
                    .contains(&("result".to_owned(), result.to_owned()))
            );
        }
        for state in JOB_STATES {
            assert!(
                observed
                    .label_values
                    .contains(&("state".to_owned(), state.to_owned()))
            );
        }
        for accelerator in ACCELERATORS {
            assert!(
                observed
                    .label_values
                    .contains(&("accelerator".to_owned(), accelerator.to_owned()))
            );
        }
        for reason in FailoverReason::ALL {
            assert!(
                observed
                    .label_values
                    .contains(&("reason".to_owned(), reason.as_str().to_owned()))
            );
        }
        for reason in RejectReason::ALL {
            assert!(
                observed
                    .label_values
                    .contains(&("reason".to_owned(), reason.as_str().to_owned()))
            );
        }
        assert!(observed.names.contains(TRANSCODE_LEASE_LOST_TOTAL));
    }

    #[test]
    fn job_result_classifies_exit_codes() {
        assert_eq!(JobResult::from_exit_code(Some(0)), JobResult::Finished);
        assert_eq!(JobResult::from_exit_code(Some(1)), JobResult::Failed);
        assert_eq!(JobResult::from_exit_code(Some(-9)), JobResult::Failed);
        assert_eq!(JobResult::from_exit_code(None), JobResult::Failed);
    }

    #[test]
    fn nothing_is_recorded_until_install() {
        assert!(INSTRUMENTS.get().is_none());
        let tracker = JobTracker::start("local", "qsv", Some(0));
        tracker.record_start(Duration::from_secs(1));
        tracker.finish(JobResult::Finished);
        record_segment_publish_seconds(0.1);
        record_failover(FailoverReason::Handoff);
        record_lease_lost();
        record_rejected(RejectReason::AtCapacity);
        set_queue_depth(4);
        assert!(INSTRUMENTS.get().is_none());
    }
}
