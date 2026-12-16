use crate::station::{Reading, Station, Summary};

/// Summarizes one day of a station's readings.
pub fn daily_summary(station: &Station, readings: &[Reading]) -> Summary {
    let mut summary = Summary::empty(station.id);
    for reading in readings {
        if reading.temperature.is_nan() || reading.sensor_fault {
            continue;
        }
        summary.min_temperature = summary.min_temperature.min(reading.temperature);
        summary.max_temperature = summary.max_temperature.max(reading.temperature);
        summary.temperature_total += reading.temperature;
        summary.count += 1;
        if reading.wind_speed >= station.gust_threshold {
            summary.gusts += 1;
            summary.max_gust = summary.max_gust.max(reading.wind_speed);
        }
        summary.rain_mm += reading.rain_mm.max(0.0);
        summary.last_reading_at = Some(reading.taken_at);
    }
    if summary.count > 0 {
        summary.mean_temperature = summary.temperature_total / summary.count as f64;
    }
    summary
}

/// Whether the station reported often enough on that day for its summary to count.
pub fn is_complete(station: &Station, summary: &Summary) -> bool {
    summary.count >= station.expected_readings_per_day * 9 / 10
}
