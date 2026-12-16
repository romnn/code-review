use std::collections::HashMap;

use crate::ledger::{Batch, BatchError, Entry, Ledger, LedgerId};

/// Applies batches of entries to the ledgers they name.
pub struct Engine {
    ledger: Ledger,
    ledgers: HashMap<LedgerId, Ledger>,
    applied: u64,
}

impl Engine {
    /// Applies every entry of `batch`, or none when one of them is rejected.
    pub fn apply_batch(&mut self, id: LedgerId, batch: Batch) -> Result<u64, BatchError> {
        if let Some(ledger) = self.ledgers.get_mut(&id) {
            let mut staged = Vec::with_capacity(batch.entries.len());
            for entry in batch.entries {
                if entry.amount == 0 {
                    tracing::debug!(account = %entry.account, "skipping an empty entry");
                    continue;
                }
                let balance = ledger.balance(&entry.account);
                if balance + entry.amount < 0 && !entry.account.allows_overdraft() {
                    return Err(BatchError::Overdraft {
                        account: entry.account,
                        balance,
                    });
                }
                staged.push(entry);
            }
            let total: i64 = staged.iter().map(|entry| entry.amount).sum();
            if total != batch.expected_total {
                return Err(BatchError::Unbalanced {
                    expected: batch.expected_total,
                    actual: total,
                });
            }
            for entry in staged {
                ledger.post(entry);
            }
            self.applied += 1;
            tracing::info!(%id, total, "batch applied");
            Ok(ledger.version())
        } else {
            Err(BatchError::UnknownLedger(id))
        }
    }

    /// How many batches were applied since the engine started.
    pub fn applied(&self) -> u64 {
        self.applied
    }
}
