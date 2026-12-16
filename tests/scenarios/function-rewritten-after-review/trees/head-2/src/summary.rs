use crate::station::{Reading, Station, Summary, Wind};

/// Summarizes one day of a station's readings.
pub fn daily_summary(station: &Station, readings: &[Reading]) -> Summary {
    let mut summary = Summary::empty(station.id);
    for reading in readings {
        let Some(temperature) = reading.valid_temperature() else {
            summary.skipped += 1;
            continue;
        };
        summary.temperature.record(temperature);
        summary.count += 1;
        match station.classify_wind(reading.wind_speed) {
            Wind::Gust(speed) => {
                summary.gusts += 1;
                summary.max_gust = summary.max_gust.max(speed);
            }
            Wind::Calm | Wind::Steady(_) => {}
        }
        summary.rain_mm += reading.rain_mm.max(0.0);
        summary.last_reading_at = Some(reading.taken_at);
    }
    summary
}

/// Whether the station reported often enough on that day for its summary to count.
pub fn is_complete(station: &Station, summary: &Summary) -> bool {
    summary.count >= station.expected_readings_per_day * 9 / 10
}
