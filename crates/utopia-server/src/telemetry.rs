use chrono::{DateTime, Utc};
use opentelemetry::metrics::{Counter, Histogram, Meter, MeterProvider, ObservableGauge};
use opentelemetry::trace::TracerProvider;
use opentelemetry::KeyValue;
use opentelemetry_otlp::{MetricExporter, SpanExporter};
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider};
use opentelemetry_sdk::Resource;
use std::sync::{Arc, RwLock, RwLockReadGuard};
use tracing::Subscriber;
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::registry::LookupSpan;
use utopia_core::AppResult;
use utopia_store::jobs::QueueDepthRow;

#[derive(Clone, Default)]
pub struct QueueSnapshot(Arc<RwLock<Vec<QueueDepthRow>>>);

impl QueueSnapshot {
    pub fn replace(&self, rows: Vec<QueueDepthRow>) {
        *self.0.write().unwrap() = rows;
    }

    fn rows(&self) -> RwLockReadGuard<'_, Vec<QueueDepthRow>> {
        self.0.read().unwrap()
    }

    pub async fn refresh(&self, pool: &sqlx::PgPool) -> AppResult<()> {
        self.replace(utopia_store::jobs::queue_depth_by_base(pool).await?);
        Ok(())
    }
}

pub fn observe_queue_size(meter: &Meter, snapshot: &QueueSnapshot) -> ObservableGauge<i64> {
    let snapshot = snapshot.clone();
    meter
        .i64_observable_gauge("utopia.jobs.queue.size")
        .with_callback(move |observer| {
            for row in snapshot.rows().iter() {
                observer.observe(row.count, &queue_attributes(row));
            }
        })
        .build()
}

pub fn observe_oldest_wait(
    meter: &Meter,
    snapshot: &QueueSnapshot,
    now: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
) -> ObservableGauge<f64> {
    let snapshot = snapshot.clone();
    meter
        .f64_observable_gauge("utopia.jobs.queue.oldest_wait")
        .with_unit("s")
        .with_callback(move |observer| {
            for row in snapshot.rows().iter().filter(|row| row.status == "queued") {
                let wait = (now() - row.oldest).num_milliseconds() as f64 / 1000.0;
                observer.observe(wait, &queue_attributes(row));
            }
        })
        .build()
}

const CALL_DURATION_SECONDS_BOUNDARIES: [f64; 11] = [
    0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
];

#[derive(Clone)]
pub struct ModelCallMetrics {
    duration: Histogram<f64>,
    tokens: Counter<u64>,
}

impl ModelCallMetrics {
    pub fn new(meter: &Meter) -> Self {
        Self {
            duration: meter
                .f64_histogram("utopia.llm.call.duration")
                .with_unit("s")
                .with_boundaries(CALL_DURATION_SECONDS_BOUNDARIES.to_vec())
                .build(),
            tokens: meter
                .u64_counter("utopia.llm.tokens")
                .with_unit("{token}")
                .build(),
        }
    }
}

pub fn record_model_call(metrics: &ModelCallMetrics, call: &utopia_llm::CallRecord) {
    let attributes = [
        KeyValue::new("model", call.model.clone()),
        KeyValue::new("task", call.task),
        KeyValue::new("outcome", call.outcome),
    ];
    metrics
        .duration
        .record(call.duration.as_secs_f64(), &attributes);
    let Some(usage) = call.usage else {
        return;
    };
    for (kind, count) in [
        ("input", usage.prompt_tokens),
        ("output", usage.completion_tokens),
    ] {
        let mut labelled = attributes.to_vec();
        labelled.push(KeyValue::new("kind", kind));
        metrics.tokens.add(count, &labelled);
    }
}

pub fn otlp_endpoint(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    env("OTEL_EXPORTER_OTLP_ENDPOINT").filter(|endpoint| !endpoint.trim().is_empty())
}

pub fn exports_traces(env: impl Fn(&str) -> Option<String>) -> bool {
    !env("OTEL_TRACES_EXPORTER")
        .is_some_and(|exporter| exporter.trim().eq_ignore_ascii_case("none"))
}

pub fn grpc_requested(env: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    [
        "OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
    ]
    .into_iter()
    .find(|name| env(name).is_some_and(|protocol| protocol.trim().eq_ignore_ascii_case("grpc")))
}

pub fn otel_filter(env: impl Fn(&str) -> Option<String>) -> tracing_subscriber::EnvFilter {
    env("UTOPIA_OTEL_FILTER")
        .filter(|directives| !directives.trim().is_empty())
        .map_or_else(|| "info".into(), tracing_subscriber::EnvFilter::new)
}

const DEFAULT_SERVICE_NAME: &str = "utopia-server";

pub struct Telemetry {
    meter_provider: SdkMeterProvider,
    tracer_provider: Option<SdkTracerProvider>,
}

impl Telemetry {
    pub fn meter(&self) -> Meter {
        self.meter_provider.meter(DEFAULT_SERVICE_NAME)
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        if let Err(e) = self.meter_provider.shutdown() {
            tracing::warn!(error = %e, "metrics provider shutdown failed");
        }
        if let Some(Err(e)) = self
            .tracer_provider
            .as_ref()
            .map(|provider| provider.shutdown())
        {
            tracing::warn!(error = %e, "tracer provider shutdown failed");
        }
    }
}

pub type TraceLayer<S> = Option<OpenTelemetryLayer<S, SdkTracer>>;

/// Exports over OTLP http/protobuf when `OTEL_EXPORTER_OTLP_ENDPOINT` is set; startup fails if a
/// `OTEL_EXPORTER_OTLP_*PROTOCOL` variable asks for grpc, since that transport is not built in.
/// `OTEL_TRACES_EXPORTER=none` keeps metrics only. Other `OTEL_*` variables are read by the SDK.
pub fn init<S>() -> anyhow::Result<Option<(Telemetry, TraceLayer<S>)>>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    if otlp_endpoint(|name| std::env::var(name).ok()).is_none() {
        return Ok(None);
    }
    if let Some(variable) = grpc_requested(|name| std::env::var(name).ok()) {
        anyhow::bail!(
            "{variable}=grpc is not supported: OTLP export is http/protobuf only. \
             Unset it and point OTEL_EXPORTER_OTLP_ENDPOINT at the collector's HTTP receiver (usually port 4318)"
        );
    }
    let mut resource = Resource::builder();
    if std::env::var_os("OTEL_SERVICE_NAME").is_none() {
        resource = resource.with_service_name(DEFAULT_SERVICE_NAME);
    }
    let resource = resource.build();

    let meter_provider = SdkMeterProvider::builder()
        .with_resource(resource.clone())
        .with_reader(PeriodicReader::builder(MetricExporter::builder().build()?).build())
        .build();
    let tracer_provider = if exports_traces(|name| std::env::var(name).ok()) {
        Some(
            SdkTracerProvider::builder()
                .with_resource(resource)
                .with_batch_exporter(SpanExporter::builder().build()?)
                .build(),
        )
    } else {
        None
    };
    let layer = tracer_provider.as_ref().map(|provider| {
        tracing_opentelemetry::layer().with_tracer(provider.tracer(DEFAULT_SERVICE_NAME))
    });
    Ok(Some((
        Telemetry {
            meter_provider,
            tracer_provider,
        },
        layer,
    )))
}

const JOB_DURATION_SECONDS_BOUNDARIES: [f64; 10] =
    [0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0, 900.0, 3600.0];

#[derive(Clone)]
pub struct JobMetrics {
    completed: Counter<u64>,
    duration: Histogram<f64>,
}

impl JobMetrics {
    pub fn new(meter: &Meter) -> Self {
        Self {
            completed: meter.u64_counter("utopia.jobs.completed").build(),
            duration: meter
                .f64_histogram("utopia.jobs.duration")
                .with_unit("s")
                .with_boundaries(JOB_DURATION_SECONDS_BOUNDARIES.to_vec())
                .build(),
        }
    }
}

pub struct JobOutcome<'a> {
    pub kind: &'a str,
    pub outcome: &'a str,
    pub duration: std::time::Duration,
}

pub fn record_job_outcome(metrics: &JobMetrics, job: &JobOutcome) {
    let attributes = [
        KeyValue::new("kind", job.kind.to_string()),
        KeyValue::new("outcome", job.outcome.to_string()),
    ];
    metrics.completed.add(1, &attributes);
    metrics
        .duration
        .record(job.duration.as_secs_f64(), &attributes);
}

fn queue_attributes(row: &QueueDepthRow) -> [KeyValue; 3] {
    let base = row
        .kb_id
        .map_or_else(|| "none".to_string(), |id| id.to_string());
    [
        KeyValue::new("kb", base),
        KeyValue::new("lane", row.lane.to_string()),
        KeyValue::new("status", row.status.clone()),
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        exports_traces, grpc_requested, observe_oldest_wait, observe_queue_size, otel_filter,
        otlp_endpoint, record_job_outcome, record_model_call, JobMetrics, JobOutcome,
        ModelCallMetrics, QueueSnapshot,
    };
    use chrono::{Duration, Utc};
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry::trace::TracerProvider;
    use opentelemetry::KeyValue;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, GaugeDataPoint, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use std::collections::BTreeSet;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::Layer;
    use utopia_store::jobs::QueueDepthRow;
    use uuid::Uuid;

    #[test]
    fn a_debug_span_stays_out_of_the_export_by_default() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let otel_layer = tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("test"))
            .with_filter(otel_filter(|_| None));
        let subscriber = tracing_subscriber::registry().with(otel_layer);

        tracing::subscriber::with_default(subscriber, || {
            drop(tracing::info_span!(target: "utopia_server", "kept").entered());
            drop(tracing::debug_span!(target: "utopia_server", "dropped").entered());
        });
        provider.force_flush().unwrap();

        let exported: Vec<String> = exporter
            .get_finished_spans()
            .unwrap()
            .into_iter()
            .map(|span| span.name.into_owned())
            .collect();
        assert_eq!(exported, vec!["kept".to_string()]);
    }

    #[test]
    fn protocol_grpc_names_the_variable_that_asked_for_it() {
        let lookup =
            |name: &str| (name == "OTEL_EXPORTER_OTLP_PROTOCOL").then(|| "grpc".to_string());
        assert_eq!(grpc_requested(lookup), Some("OTEL_EXPORTER_OTLP_PROTOCOL"));
    }

    #[test]
    fn traces_protocol_grpc_in_capitals_is_named_too() {
        let lookup = |name: &str| {
            (name == "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL").then(|| " GRPC ".to_string())
        };
        assert_eq!(
            grpc_requested(lookup),
            Some("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL")
        );
    }

    #[test]
    fn protocol_http_protobuf_asks_for_no_grpc() {
        assert_eq!(grpc_requested(|_| Some("http/protobuf".to_string())), None);
    }

    #[test]
    fn traces_exporter_none_turns_trace_export_off() {
        let lookup = |name: &str| (name == "OTEL_TRACES_EXPORTER").then(|| "none".to_string());
        assert!(!exports_traces(lookup));
    }

    #[test]
    fn no_endpoint_leaves_export_off() {
        assert_eq!(otlp_endpoint(|_| None), None);
    }

    #[test]
    fn a_blank_endpoint_leaves_export_off() {
        assert_eq!(otlp_endpoint(|_| Some("  ".to_string())), None);
    }

    #[test]
    fn an_endpoint_turns_export_on() {
        let lookup = |name: &str| {
            (name == "OTEL_EXPORTER_OTLP_ENDPOINT").then(|| "http://collector:4318".to_string())
        };
        assert_eq!(
            otlp_endpoint(lookup),
            Some("http://collector:4318".to_string())
        );
    }

    #[test]
    fn two_queue_rows_export_two_points_labelled_by_base_lane_and_status() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let snapshot = QueueSnapshot::default();
        let _gauge = observe_queue_size(&provider.meter("utopia"), &snapshot);
        let kb_id = Uuid::new_v4();
        snapshot.replace(vec![
            queue_row(Some(kb_id), 1, "queued", 3),
            queue_row(None, 2, "running", 5),
        ]);

        provider.force_flush().unwrap();

        let expected = BTreeSet::from([
            (kb_id.to_string(), "1".to_string(), "queued".to_string(), 3),
            (
                "none".to_string(),
                "2".to_string(),
                "running".to_string(),
                5,
            ),
        ]);
        assert_eq!(exported_points(&exporter), expected);
    }

    fn queue_row(kb_id: Option<Uuid>, lane: i16, status: &str, count: i64) -> QueueDepthRow {
        QueueDepthRow {
            kb_id,
            lane,
            status: status.into(),
            count,
            oldest: Utc::now(),
        }
    }

    type ExportedPoint = (String, String, String, i64);

    fn labels<T>(point: &GaugeDataPoint<T>) -> (String, String, String) {
        let attr = |key: &str| {
            point
                .attributes()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.to_string())
                .unwrap()
        };
        (attr("kb"), attr("lane"), attr("status"))
    }

    fn exported_points(exporter: &InMemoryMetricExporter) -> BTreeSet<ExportedPoint> {
        exporter
            .get_finished_metrics()
            .unwrap()
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .filter_map(|metric| match metric.data() {
                AggregatedMetrics::I64(MetricData::Gauge(gauge)) => Some(gauge),
                _ => None,
            })
            .flat_map(|gauge| gauge.data_points())
            .map(|point| {
                let (kb, lane, status) = labels(point);
                (kb, lane, status, point.value())
            })
            .collect()
    }

    #[test]
    fn a_job_queued_ninety_seconds_ago_reports_a_ninety_second_wait() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let snapshot = QueueSnapshot::default();
        let now = Utc::now();
        let _gauge = observe_oldest_wait(&provider.meter("utopia"), &snapshot, move || now);
        let kb_id = Uuid::new_v4();
        snapshot.replace(vec![
            QueueDepthRow {
                oldest: now - Duration::seconds(90),
                ..queue_row(Some(kb_id), 0, "queued", 3)
            },
            QueueDepthRow {
                oldest: now - Duration::seconds(600),
                ..queue_row(Some(kb_id), 0, "running", 1)
            },
        ]);

        provider.force_flush().unwrap();

        let expected = vec![(
            kb_id.to_string(),
            "0".to_string(),
            "queued".to_string(),
            90.0,
        )];
        assert_eq!(exported_wait_points(&exporter), expected);
    }

    fn exported_wait_points(
        exporter: &InMemoryMetricExporter,
    ) -> Vec<(String, String, String, f64)> {
        exporter
            .get_finished_metrics()
            .unwrap()
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .filter_map(|metric| match metric.data() {
                AggregatedMetrics::F64(MetricData::Gauge(gauge)) => Some(gauge),
                _ => None,
            })
            .flat_map(|gauge| gauge.data_points())
            .map(|point| {
                let (kb, lane, status) = labels(point);
                (kb, lane, status, point.value())
            })
            .collect()
    }

    #[test]
    fn a_retried_job_counts_once_and_records_its_time() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let metrics = JobMetrics::new(&provider.meter("utopia"));

        record_job_outcome(
            &metrics,
            &JobOutcome {
                kind: "extract",
                outcome: "retry",
                duration: std::time::Duration::from_secs(3),
            },
        );
        provider.force_flush().unwrap();

        let mut exported = Vec::new();
        let mut bounds: Vec<f64> = Vec::new();
        for metric in exporter
            .get_finished_metrics()
            .unwrap()
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
        {
            match metric.data() {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                    exported.extend(sum.data_points().map(|p| {
                        (
                            metric.name().to_string(),
                            p.value() as f64,
                            job_labels(p.attributes()),
                        )
                    }))
                }
                AggregatedMetrics::F64(MetricData::Histogram(hist)) => {
                    exported.extend(hist.data_points().map(|p| {
                        bounds = p.bounds().collect();
                        (
                            metric.name().to_string(),
                            p.sum(),
                            job_labels(p.attributes()),
                        )
                    }))
                }
                _ => {}
            }
        }
        exported.sort_by(|a, b| a.0.cmp(&b.0));

        let labels = vec![
            ("kind".to_string(), "extract".to_string()),
            ("outcome".to_string(), "retry".to_string()),
        ];
        assert_eq!(
            exported,
            vec![
                ("utopia.jobs.completed".to_string(), 1.0, labels.clone()),
                ("utopia.jobs.duration".to_string(), 3.0, labels),
            ]
        );
        assert_eq!(
            bounds,
            [0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0, 900.0, 3600.0]
        );
    }

    fn job_labels<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> Vec<(String, String)> {
        let mut labels: Vec<_> = attributes
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect();
        labels.sort();
        labels
    }

    #[tokio::test]
    async fn a_refresh_exports_the_queued_job_of_a_new_base() -> anyhow::Result<()> {
        let Some(url) = utopia_store::test_db::url() else {
            return Ok(());
        };
        let pool = sqlx::PgPool::connect(&url).await?;
        let (org, ws, kb_id) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("INSERT INTO organizations (id, name) VALUES ($1, 'queue-refresh-test')")
            .bind(org)
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO workspaces (id, org_id, name) VALUES ($1, $2, 'queue-refresh-test')",
        )
        .bind(ws)
        .bind(org)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO knowledge_bases (id, workspace_id, name) VALUES ($1, $2, 'queue-refresh-test')",
        )
        .bind(kb_id)
        .bind(ws)
        .execute(&pool)
        .await?;

        let run = async {
            sqlx::query("INSERT INTO jobs (kind, payload) VALUES ('noop', $1)")
                .bind(serde_json::json!({ "kb_id": kb_id }))
                .execute(&pool)
                .await?;
            let exporter = InMemoryMetricExporter::default();
            let provider = SdkMeterProvider::builder()
                .with_periodic_exporter(exporter.clone())
                .build();
            let snapshot = QueueSnapshot::default();
            let _gauge = observe_queue_size(&provider.meter("utopia"), &snapshot);

            snapshot.refresh(&pool).await?;
            provider.force_flush()?;

            let own_points: BTreeSet<_> = exported_points(&exporter)
                .into_iter()
                .filter(|(kb, ..)| *kb == kb_id.to_string())
                .collect();
            let expected =
                BTreeSet::from([(kb_id.to_string(), "0".to_string(), "queued".to_string(), 1)]);
            assert_eq!(own_points, expected);
            Ok::<_, anyhow::Error>(())
        }
        .await;

        let _ = sqlx::query("DELETE FROM jobs WHERE payload->>'kb_id' = $1")
            .bind(kb_id.to_string())
            .execute(&pool)
            .await;
        let _ = sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(org)
            .execute(&pool)
            .await;
        run
    }

    #[test]
    fn a_model_call_exports_its_duration_and_input_and_output_tokens() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let metrics = ModelCallMetrics::new(&provider.meter("utopia"));

        record_model_call(
            &metrics,
            &utopia_llm::CallRecord {
                model: "gpt-x".to_string(),
                task: "chat",
                duration: Duration::milliseconds(1500).to_std().unwrap(),
                outcome: "ok",
                usage: Some(utopia_llm::Usage {
                    prompt_tokens: 120,
                    completion_tokens: 30,
                }),
            },
        );
        provider.force_flush().unwrap();

        let mut durations = Vec::new();
        let mut bounds: Vec<f64> = Vec::new();
        let mut tokens = BTreeSet::new();
        for metric in exporter
            .get_finished_metrics()
            .unwrap()
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
        {
            match metric.data() {
                AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
                    durations.extend(histogram.data_points().map(|point| {
                        bounds = point.bounds().collect();
                        (point_labels(point.attributes()), point.count(), point.sum())
                    }))
                }
                AggregatedMetrics::U64(MetricData::Sum(sum)) => tokens.extend(
                    sum.data_points()
                        .map(|point| (point_labels(point.attributes()), point.value())),
                ),
                _ => {}
            }
        }

        let labelled = |kind: Option<&str>| {
            let mut labels = vec![
                ("model".to_string(), "gpt-x".to_string()),
                ("outcome".to_string(), "ok".to_string()),
                ("task".to_string(), "chat".to_string()),
            ];
            labels.extend(kind.map(|kind| ("kind".to_string(), kind.to_string())));
            labels.sort();
            labels
        };
        assert_eq!(durations, vec![(labelled(None), 1, 1.5)]);
        assert_eq!(
            bounds,
            [0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0]
        );
        assert_eq!(
            tokens,
            BTreeSet::from([
                (labelled(Some("input")), 120),
                (labelled(Some("output")), 30)
            ])
        );
    }

    fn point_labels<'a>(
        attributes: impl Iterator<Item = &'a opentelemetry::KeyValue>,
    ) -> Vec<(String, String)> {
        let mut labels: Vec<_> = attributes
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect();
        labels.sort();
        labels
    }
}
