use std::time::Instant;

use crate::config::MetricsConfig;
use crate::registry::Registry;

/// Records how long a request took and how it ended, when metrics are on.
pub fn record_request(config: &MetricsConfig, registry: &Registry, route: &str, started: Instant, status: u16) {
    if config.enabled {
        let elapsed = started.elapsed().as_secs_f64();
        let class = match status {
            200..=299 => "2xx",
            300..=399 => "3xx",
            400..=499 => "4xx",
            _ => "5xx",
        };
        registry.histogram("http_request_seconds", &[("route", route)]).observe(elapsed);
        registry.counter("http_requests_total", &[("route", route), ("class", class)]).increment();
    }
}
