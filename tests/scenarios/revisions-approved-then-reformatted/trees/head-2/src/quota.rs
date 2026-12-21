use std::collections::HashMap;

/// Bytes each tenant may store, and what it stores now.
pub struct Quotas {
    limits: HashMap<String, u64>,
    used: HashMap<String, u64>,
}

impl Quotas {
    /// Records `bytes` more for `tenant`, unless that would take it over its limit.
    pub fn reserve(&mut self, tenant: &str, bytes: u64) -> Result<u64, QuotaError> {
        let limit = self
            .limits
            .get(tenant)
            .copied()
            .ok_or_else(|| QuotaError::UnknownTenant(tenant.to_owned()))?;
        let used = self.used.entry(tenant.to_owned()).or_default();
        if *used + bytes > limit {
            return Err(QuotaError::Exceeded {
                tenant: tenant.to_owned(),
                limit,
                wanted: *used + bytes,
            });
        }
        *used += bytes;
        Ok(limit - *used)
    }
}
