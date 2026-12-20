use std::time::Duration;

use crate::error::ConfigError;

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
