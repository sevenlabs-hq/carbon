//! Lock-free metrics primitives + global registry + exporter trait.
//!
//! # Components
//!
//! - [`Counter`], [`Gauge`], [`Histogram`] — atomic primitives. Cheap enough to
//!   use on the hot path: relaxed atomics, with `Histogram::record` also adding
//!   to the sum in a compare-exchange loop.
//! - [`Metric`] — common name/help interface.
//! - [`MetricsRegistry`] — process-wide singleton (`MetricsRegistry::global()`)
//!   that owns references to every registered metric and produces
//!   [`MetricsSnapshot`]s on demand.
//! - [`MetricsExporter`] — trait implemented by metric backends
//!   (`carbon-log-metrics`, `carbon-prometheus-metrics`). The pipeline calls
//!   `initialize` when it starts and, when it stops, `export(snapshot)` once
//!   and then `shutdown`; an exporter error ends `run()` and skips the
//!   remaining calls. A backend that reports while the pipeline runs does so
//!   itself: `carbon-log-metrics` exports on a timer, and
//!   `carbon-prometheus-metrics` serves the registry over HTTP when its server
//!   runs.

use {
    crate::error::CarbonResult,
    std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock, RwLock,
    },
};

static REGISTRY: LazyLock<MetricsRegistry> = LazyLock::new(|| MetricsRegistry {
    counters: RwLock::new(Vec::new()),
    gauges: RwLock::new(Vec::new()),
    histograms: RwLock::new(Vec::new()),
});

/// Common interface across `Counter` / `Gauge` / `Histogram`.
pub trait Metric: Send + Sync {
    fn name(&self) -> &'static str;
    fn help(&self) -> &'static str {
        ""
    }
}

/// Monotonically increasing u64 counter. `inc` is a single relaxed
/// `fetch_add`; safe to use in hot paths.
pub struct Counter {
    name: &'static str,
    help: &'static str,
    value: AtomicU64,
}

impl Counter {
    pub const fn new(name: &'static str, help: &'static str) -> Self {
        Self {
            name,
            help,
            value: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn inc(&self) {
        self.inc_by(1);
    }

    #[inline]
    pub fn inc_by(&self, v: u64) {
        self.value.fetch_add(v, Ordering::Relaxed);
    }

    #[inline]
    pub fn get(&self) -> u64 {
        self.value.load(Ordering::Relaxed)
    }
}

impl Metric for Counter {
    fn name(&self) -> &'static str {
        self.name
    }

    fn help(&self) -> &'static str {
        self.help
    }
}

/// Set/get/add f64 gauge backed by an `AtomicU64` of bit-cast bits.
/// Use for instantaneous values (queue depth, current slot, etc.).
pub struct Gauge {
    name: &'static str,
    help: &'static str,
    value: AtomicU64,
}

impl Gauge {
    pub const fn new(name: &'static str, help: &'static str) -> Self {
        Self {
            name,
            help,
            value: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn set(&self, value: f64) {
        self.value.store(value.to_bits(), Ordering::Relaxed);
    }

    #[inline]
    pub fn add(&self, delta: f64) {
        self.value
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some((f64::from_bits(current) + delta).to_bits())
            })
            .ok();
    }

    #[inline]
    pub fn get(&self) -> f64 {
        f64::from_bits(self.value.load(Ordering::Relaxed))
    }
}

impl Metric for Gauge {
    fn name(&self) -> &'static str {
        self.name
    }

    fn help(&self) -> &'static str {
        self.help
    }
}

/// Bucketed f64 histogram with explicit upper boundaries supplied at
/// construction. `record(v)` increments the matching bucket and the
/// running sum.
pub struct Histogram {
    name: &'static str,
    help: &'static str,
    buckets: Vec<AtomicU64>,
    boundaries: Vec<f64>,
    sum: AtomicU64,
}

impl Histogram {
    pub fn new(name: &'static str, help: &'static str, boundaries: Vec<f64>) -> Self {
        let bucket_count = boundaries.len() + 1;
        let mut buckets = Vec::with_capacity(bucket_count);
        for _ in 0..bucket_count {
            buckets.push(AtomicU64::new(0));
        }

        Self {
            name,
            help,
            buckets,
            boundaries,
            sum: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn record(&self, value: f64) {
        let bucket = self.find_bucket(value);
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        self.add_sum(value);
    }

    #[inline]
    fn add_sum(&self, delta: f64) {
        self.sum
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some((f64::from_bits(current) + delta).to_bits())
            })
            .ok();
    }

    fn find_bucket(&self, value: f64) -> usize {
        match self
            .boundaries
            .binary_search_by(|b| b.partial_cmp(&value).unwrap_or(std::cmp::Ordering::Equal))
        {
            Ok(i) => i,
            Err(i) => i,
        }
    }

    pub fn get(&self) -> HistogramSnapshot {
        let mut counts = Vec::with_capacity(self.buckets.len());
        for bucket in &self.buckets {
            counts.push(bucket.load(Ordering::Relaxed));
        }
        let sum_f64 = f64::from_bits(self.sum.load(Ordering::Relaxed));
        HistogramSnapshot {
            counts,
            boundaries: self.boundaries.clone(),
            sum: sum_f64,
        }
    }
}

impl Metric for Histogram {
    fn name(&self) -> &'static str {
        self.name
    }

    fn help(&self) -> &'static str {
        self.help
    }
}

pub struct HistogramSnapshot {
    pub counts: Vec<u64>,
    pub boundaries: Vec<f64>,
    pub sum: f64,
}

pub struct MetricsSnapshot {
    pub counters: Vec<(&'static str, &'static str, u64)>,
    pub gauges: Vec<(&'static str, &'static str, f64)>,
    pub histograms: Vec<(&'static str, &'static str, HistogramSnapshot)>,
}

/// Process-wide registry that owns `&'static` references to every
/// metric registered by datasources, decoders, and the pipeline. Access
/// the singleton via [`MetricsRegistry::global`].
pub struct MetricsRegistry {
    counters: RwLock<Vec<&'static Counter>>,
    gauges: RwLock<Vec<&'static Gauge>>,
    histograms: RwLock<Vec<&'static Histogram>>,
}

impl MetricsRegistry {
    pub fn global() -> &'static MetricsRegistry {
        &REGISTRY
    }

    // Datasources register their metrics in `consume()`, so two datasources of
    // the same kind register the same statics twice. The `register_*` functions
    // skip a metric that is already registered, so each one is exported once.
    pub fn register_counter(&self, counter: &'static Counter) {
        let mut counters = self
            .counters
            .write()
            .expect("metrics counters lock poisoned");
        if !counters
            .iter()
            .any(|registered| std::ptr::eq(*registered, counter))
        {
            counters.push(counter);
        }
    }

    pub fn register_gauge(&self, gauge: &'static Gauge) {
        let mut gauges = self.gauges.write().expect("metrics gauges lock poisoned");
        if !gauges
            .iter()
            .any(|registered| std::ptr::eq(*registered, gauge))
        {
            gauges.push(gauge);
        }
    }

    pub fn register_histogram(&self, histogram: &'static Histogram) {
        let mut histograms = self
            .histograms
            .write()
            .expect("metrics histograms lock poisoned");
        if !histograms
            .iter()
            .any(|registered| std::ptr::eq(*registered, histogram))
        {
            histograms.push(histogram);
        }
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let counters = self
            .counters
            .read()
            .expect("metrics counters lock poisoned");
        let gauges = self.gauges.read().expect("metrics gauges lock poisoned");
        let histograms = self
            .histograms
            .read()
            .expect("metrics histograms lock poisoned");

        let counter_data: Vec<(&'static str, &'static str, u64)> = counters
            .iter()
            .map(|c| (c.name(), c.help(), c.get()))
            .collect();

        let gauge_data: Vec<(&'static str, &'static str, f64)> = gauges
            .iter()
            .map(|g| (g.name(), g.help(), g.get()))
            .collect();

        let histogram_data: Vec<(&'static str, &'static str, HistogramSnapshot)> = histograms
            .iter()
            .map(|h| (h.name(), h.help(), h.get()))
            .collect();

        MetricsSnapshot {
            counters: counter_data,
            gauges: gauge_data,
            histograms: histogram_data,
        }
    }
}

/// Sink for `MetricsSnapshot`s. Implemented by `carbon-log-metrics`
/// (the `log` crate) and `carbon-prometheus-metrics` (HTTP scrape endpoint).
/// Register via `PipelineBuilder::metrics(Arc::new(MyExporter))`.
pub trait MetricsExporter: Send + Sync {
    fn initialize(self: Arc<Self>) -> CarbonResult<()> {
        let _ = self;
        Ok(())
    }

    fn export(&self, snapshot: &MetricsSnapshot) -> CarbonResult<()>;

    fn shutdown(&self) -> CarbonResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static COUNTER: Counter = Counter::new("test_counter", "");
    static GAUGE: Gauge = Gauge::new("test_gauge", "");
    static HISTOGRAM: LazyLock<Histogram> =
        LazyLock::new(|| Histogram::new("test_histogram", "", vec![1.0]));

    #[test]
    fn registering_a_metric_twice_exports_it_once() {
        let registry = MetricsRegistry {
            counters: RwLock::new(Vec::new()),
            gauges: RwLock::new(Vec::new()),
            histograms: RwLock::new(Vec::new()),
        };

        for _ in 0..2 {
            registry.register_counter(&COUNTER);
            registry.register_gauge(&GAUGE);
            registry.register_histogram(&HISTOGRAM);
        }

        let snapshot = registry.snapshot();
        assert_eq!(snapshot.counters.len(), 1);
        assert_eq!(snapshot.gauges.len(), 1);
        assert_eq!(snapshot.histograms.len(), 1);
    }
}
