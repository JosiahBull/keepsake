//! Opt-in OTLP/HTTP. Build records from the HTTP contract only. Forwarding the
//! general tracing subscriber would also forward profile IDs and error text.
use anyhow::{Context as _, ensure};
use axum::http::{HeaderMap, Method, StatusCode};
use opentelemetry::{
    Context, KeyValue,
    logs::{LogRecord, Logger, LoggerProvider, Severity},
    metrics::{Histogram, MeterProvider},
    propagation::TextMapPropagator,
    trace::{Span as _, SpanKind, Status, Tracer, TracerProvider},
};
use opentelemetry_otlp::{Compression, Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{
    Resource,
    logs::{SdkLogger, SdkLoggerProvider},
    metrics::SdkMeterProvider,
    propagation::TraceContextPropagator,
    trace::{SdkTracer, SdkTracerProvider, Span},
};
use std::{collections::HashMap, time::Duration};

pub struct Telemetry {
    traces: SdkTracerProvider,
    metrics: SdkMeterProvider,
    logs: SdkLoggerProvider,
}

impl Telemetry {
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let endpoint = match std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT") {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(error) => return Err(error).context("read OTEL_EXPORTER_OTLP_ENDPOINT"),
        };
        Self::new(endpoint.trim())
    }

    fn new(base: &str) -> anyhow::Result<Option<Self>> {
        if base.is_empty() {
            return Ok(None);
        }
        let url = reqwest::Url::parse(base).context("invalid OTEL_EXPORTER_OTLP_ENDPOINT")?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "OTEL_EXPORTER_OTLP_ENDPOINT must be an HTTP(S) base URL without credentials, query or fragment"
        );
        let base = base.trim_end_matches('/');
        let service = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "keepsake".into());
        let resource = Resource::builder()
            .with_service_name(service)
            .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
            .build();
        let spans = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_protocol(Protocol::HttpBinary)
            .with_endpoint(format!("{base}/v1/traces"))
            .with_compression(Compression::Gzip)
            .with_timeout(Duration::from_secs(2))
            .build()?;
        let measurements = opentelemetry_otlp::MetricExporter::builder()
            .with_http()
            .with_protocol(Protocol::HttpBinary)
            .with_endpoint(format!("{base}/v1/metrics"))
            .with_compression(Compression::Gzip)
            .with_timeout(Duration::from_secs(2))
            .build()?;
        let records = opentelemetry_otlp::LogExporter::builder()
            .with_http()
            .with_protocol(Protocol::HttpBinary)
            .with_endpoint(format!("{base}/v1/logs"))
            .with_compression(Compression::Gzip)
            .with_timeout(Duration::from_secs(2))
            .build()?;
        Ok(Some(Self {
            traces: SdkTracerProvider::builder()
                .with_resource(resource.clone())
                .with_batch_exporter(spans)
                .build(),
            metrics: SdkMeterProvider::builder()
                .with_resource(resource.clone())
                .with_periodic_exporter(measurements)
                .build(),
            logs: SdkLoggerProvider::builder()
                .with_resource(resource)
                .with_batch_exporter(records)
                .build(),
        }))
    }

    pub fn requests(&self) -> Requests {
        Requests {
            tracer: self.traces.tracer("keepsake"),
            logger: self.logs.logger("keepsake"),
            duration: self
                .metrics
                .meter("keepsake")
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_boundaries(vec![
                    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1., 2.5, 5., 7.5, 10.,
                ])
                .build(),
        }
    }

    // The SDK flushes synchronously. Keep one wall-clock budget even if a
    // collector is unreachable or a processor ignores its shutdown timeout.
    pub fn shutdown(self) {
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for result in [
                self.logs.shutdown(),
                self.traces.shutdown(),
                self.metrics.shutdown(),
            ] {
                if result.is_err() {
                    tracing::warn!("could not flush telemetry");
                }
            }
            let _ = done.send(());
        });
        if wait.recv_timeout(Duration::from_secs(2)).is_err() {
            tracing::warn!("telemetry flush deadline exceeded");
        }
    }
}

#[derive(Clone)]
pub struct Requests {
    tracer: SdkTracer,
    logger: SdkLogger,
    duration: Histogram<f64>,
}

fn parent(headers: &HeaderMap) -> Context {
    // Pass only traceparent. In particular, don't forward vendor state or baggage.
    let mut values = headers.get_all("traceparent").iter();
    let Some(value) = values
        .next()
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() == 55 && values.next().is_none())
    else {
        return Context::new();
    };
    let fields = HashMap::from([("traceparent".to_owned(), value.to_owned())]);
    TraceContextPropagator::new().extract_with_context(&Context::new(), &fields)
}

pub(crate) fn method_name(method: &Method) -> &'static str {
    match method.as_str() {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "OPTIONS" => "OPTIONS",
        "CONNECT" => "CONNECT",
        "TRACE" => "TRACE",
        _ => "_OTHER",
    }
}

impl Requests {
    pub(crate) fn start(&self, headers: &HeaderMap, method: &str, route: &str) -> Span {
        self.tracer
            .span_builder(format!("{method} {route}"))
            .with_kind(SpanKind::Server)
            .start_with_context(&self.tracer, &parent(headers))
    }

    pub(crate) fn finish(
        &self,
        mut span: Span,
        method: &'static str,
        route: &str,
        status: StatusCode,
        elapsed: Duration,
    ) {
        let code = i64::from(status.as_u16());
        let attributes = [
            KeyValue::new("http.request.method", method),
            KeyValue::new("http.route", route.to_owned()),
            KeyValue::new("http.response.status_code", code),
        ];
        self.duration.record(elapsed.as_secs_f64(), &attributes);
        span.set_attributes(attributes);
        if status.is_server_error() {
            span.set_status(Status::error("server error"));
        }

        let mut log = self.logger.create_log_record();
        let context = span.span_context();
        log.set_trace_context(
            context.trace_id(),
            context.span_id(),
            Some(context.trace_flags()),
        );
        log.set_body("request complete".into());
        log.set_severity_number(if status.is_server_error() {
            Severity::Error
        } else {
            Severity::Info
        });
        log.add_attribute("http.request.method", method);
        log.add_attribute("http.route", route.to_owned());
        log.add_attribute("http.response.status_code", code);
        log.add_attribute("duration_ms", elapsed.as_secs_f64() * 1000.);
        self.logger.emit(log);
        span.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::TraceContextExt;

    #[test]
    fn disabled_or_invalid_endpoint_builds_no_exporter() {
        assert!(Telemetry::new("").unwrap().is_none());
        for invalid in [
            "grpc://localhost",
            "not a url",
            "http://localhost/?key=secret",
            "http://user@example.org",
        ] {
            assert!(Telemetry::new(invalid).is_err());
        }
    }

    #[test]
    fn only_a_single_valid_parent_is_accepted() {
        let mut headers = HeaderMap::new();
        assert!(!parent(&headers).has_active_span());
        headers.insert("traceparent", "invalid".parse().unwrap());
        assert!(!parent(&headers).has_active_span());
        let value = "00-afeed00123456789abcdef0123456789-1234567890abcdef-01";
        headers.insert("traceparent", value.parse().unwrap());
        headers.insert("tracestate", "test=private".parse().unwrap());
        let cx = parent(&headers);
        assert!(cx.span().span_context().is_remote());
        assert!(cx.span().span_context().trace_state().header().is_empty());
        headers.append("traceparent", value.parse().unwrap());
        assert!(!parent(&headers).has_active_span());
        assert_eq!(
            method_name(&Method::from_bytes(b"PRIVATE").unwrap()),
            "_OTHER"
        );
    }
}
