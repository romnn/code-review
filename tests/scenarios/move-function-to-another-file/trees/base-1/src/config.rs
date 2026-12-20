use std::collections::HashMap;
use std::time::Duration;

use crate::error::ConfigError;

/// Settings read from the service's `key = value` file.
#[derive(Debug, Default)]
pub struct Config {
    pub listen: String,
    pub read_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_body_bytes: u64,
}

impl Config {
    /// Parses `source`, one `key = value` per line; `#` starts a comment.
    pub fn parse(source: &str) -> Result<Self, ConfigError> {
        let mut values = HashMap::new();
        for (number, line) in source.lines().enumerate() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or(ConfigError::Syntax { line: number + 1 })?;
            values.insert(key.trim(), value.trim());
        }
        Ok(Self {
            listen: values.get("listen").copied().unwrap_or("127.0.0.1:8080").to_owned(),
            read_timeout: parse_duration(values.get("read_timeout").copied().unwrap_or("30s"))?,
            idle_timeout: parse_duration(values.get("idle_timeout").copied().unwrap_or("90s"))?,
            max_body_bytes: values
                .get("max_body_bytes")
                .map_or(Ok(1 << 20), |value| value.parse())
                .map_err(|_| ConfigError::Value("max_body_bytes"))?,
        })
    }
}

/// Parses a duration such as `250ms`, `30s` or `5m`.
pub fn parse_duration(text: &str) -> Result<Duration, ConfigError> {
    let split = text
        .find(|letter: char| !letter.is_ascii_digit())
        .ok_or(ConfigError::Unit(text.to_owned()))?;
    let (amount, unit) = text.split_at(split);
    let amount: u64 = amount.parse().map_err(|_| ConfigError::Unit(text.to_owned()))?;
    match unit {
        "ms" => Ok(Duration::from_millis(amount)),
        "s" => Ok(Duration::from_secs(amount)),
        "m" => Ok(Duration::from_secs(amount * 60)),
        _ => Err(ConfigError::Unit(text.to_owned())),
    }
}
