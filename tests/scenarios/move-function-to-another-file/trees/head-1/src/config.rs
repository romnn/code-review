use std::collections::HashMap;
use std::time::Duration;

use crate::error::ConfigError;
use crate::units::parse_duration;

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
