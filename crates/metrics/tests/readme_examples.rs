//! Mirrors of the examples in `README.md`. Keep the two in step.
//!
//! The record-and-scrape example needs `prometheus` and `testing`, the flush and trace examples
//! need `testing`, the OTLP example needs `otlp` and `testing`, and the sender example needs
//! `http` (it only has to compile).
#![cfg(any(feature = "testing", feature = "http"))]

#[cfg(feature = "prometheus")]
mod prometheus_example {
    use std::sync::Arc;

    use pawells_core::clock::ManualClock;
    use pawells_metrics::prometheus::scrape;
    use pawells_metrics::{Attributes, Key, Resource, Telemetry, TelemetryError, Value};

    #[test]
    fn record_and_scrape() -> Result<(), TelemetryError> {
        let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
            .clock(Arc::new(ManualClock::new(1_000)))
            .metrics_pull(true)
            .build()?;

        let meter = telemetry.meter("my.crate");
        let jobs = meter
            .counter::<u64>("jobs.done")
            .label_names(&["queue"])
            .build()?;
        let latency = meter.histogram("job.duration").unit("s").build()?;

        jobs.add(
            3,
            &Attributes::from_pairs([(Key::new("queue")?, Value::from("a"))]),
        );
        latency.record(0.2, &Attributes::new());

        let response = scrape(&telemetry, Some("text/plain"));
        assert!(response.body().contains("jobs_done_total{queue=\"a\"} 3"));
        assert_eq!(
            response.content_type(),
            "text/plain; version=0.0.4; charset=utf-8"
        );
        Ok(())
    }
}

#[cfg(feature = "testing")]
mod testing_examples {
    use std::sync::Arc;
    use std::time::Duration;

    use pawells_core::clock::ManualClock;
    use pawells_metrics::testing::FixedIds;
    use pawells_metrics::{
        Attributes, InMemoryMetricExporter, InMemorySpanExporter, Resource, SpanKind, Telemetry,
        TelemetryError,
    };

    #[test]
    fn flush_to_an_exporter() -> Result<(), TelemetryError> {
        let exporter = Arc::new(InMemoryMetricExporter::new());
        let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
            .clock(Arc::new(ManualClock::new(1_000)))
            .exporter(exporter.clone())
            .build()?;
        let jobs = telemetry
            .meter("my.crate")
            .counter::<u64>("jobs.done")
            .build()?;
        jobs.add(1, &Attributes::new());

        let report = telemetry.force_flush(Duration::from_secs(1));
        assert_eq!(report.exported(), 1);
        assert_eq!(exporter.snapshots().len(), 1);
        let _ = telemetry.shutdown(Duration::from_secs(1));
        Ok(())
    }

    #[test]
    fn trace_one_span_and_flush() -> Result<(), TelemetryError> {
        let exporter = Arc::new(InMemorySpanExporter::new());
        let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
            .clock(Arc::new(ManualClock::new(1_000)))
            .span_exporter(exporter.clone())
            .id_generator(Arc::new(FixedIds::new(1)))
            .build()?;

        let tracer = telemetry.tracer("my.crate");
        let span = tracer
            .span("job.run")
            .kind(SpanKind::Internal)
            .attribute("queue", "a")
            .start();
        span.end();

        let report = telemetry.force_flush(Duration::from_secs(1));
        assert_eq!(report.exported(), 1);
        assert_eq!(exporter.spans().len(), 1);
        Ok(())
    }
}

#[cfg(all(feature = "otlp", feature = "testing"))]
mod otlp_example {
    use std::sync::Arc;
    use std::time::Duration;

    use pawells_core::clock::ManualClock;
    use pawells_metrics::testing::FixedIds;
    use pawells_metrics::{
        Attributes, Endpoint, EndpointOptions, OtlpMetricExporter, OtlpTraceExporter,
        RecordingTransport, Resource, Telemetry,
    };

    #[test]
    fn export_otlp_json_through_a_transport() -> Result<(), Box<dyn std::error::Error>> {
        let transport = Arc::new(RecordingTransport::new());
        let endpoint = Endpoint::parse("https://otel.example.com", &EndpointOptions::default())?;
        let metrics = OtlpMetricExporter::builder(endpoint.clone(), transport.clone()).build()?;
        let traces = OtlpTraceExporter::builder(endpoint, transport.clone()).build()?;

        let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
            .clock(Arc::new(ManualClock::new(1_000)))
            .exporter(Arc::new(metrics))
            .span_exporter(Arc::new(traces))
            .id_generator(Arc::new(FixedIds::new(1)))
            .build()?;

        let jobs = telemetry
            .meter("my.crate")
            .counter::<u64>("jobs.done")
            .build()?;
        jobs.add(1, &Attributes::new());
        telemetry.tracer("my.crate").span("job.run").start().end();

        let report = telemetry.force_flush(Duration::from_secs(1));
        assert_eq!(report.exported(), 2);
        let urls: Vec<String> = transport
            .requests()
            .iter()
            .map(|r| r.url().to_owned())
            .collect();
        assert_eq!(
            urls,
            [
                "https://otel.example.com/v1/metrics",
                "https://otel.example.com/v1/traces"
            ]
        );
        Ok(())
    }
}

#[cfg(feature = "http")]
mod http_example {
    use std::sync::Arc;
    use std::time::Duration;

    use pawells_core::ids::Entropy;
    use pawells_core_native::clock::SystemClock;
    use pawells_metrics::{
        Endpoint, EndpointOptions, EntropyIds, HttpTransport, HttpTransportConfig,
        OtlpTraceExporter, Resource, SenderConfig, Telemetry,
    };

    /// Compiled, never called: the README example would contact a host.
    #[expect(dead_code, reason = "the README example only has to compile")]
    fn start(entropy: Arc<dyn Entropy + Send + Sync>) -> Result<(), Box<dyn std::error::Error>> {
        let endpoint = Endpoint::parse(
            "https://tempo.example.com:4318",
            &EndpointOptions::default(),
        )?;
        let transport = Arc::new(HttpTransport::new(HttpTransportConfig::default())?);
        let exporter = OtlpTraceExporter::builder(endpoint, transport).build()?;

        let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
            .clock(Arc::new(SystemClock))
            .id_generator(Arc::new(EntropyIds::new(entropy.clone())))
            .span_sender(
                Arc::new(exporter),
                SenderConfig::default().with_entropy(entropy),
            )
            .build()?;

        telemetry.tracer("my.crate").span("job.run").start().end();
        let _report = telemetry.shutdown(Duration::from_secs(5));
        Ok(())
    }
}
