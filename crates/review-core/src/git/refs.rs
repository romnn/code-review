//! Ref transactions in a private repository.

use super::PrivateRepo;
use crate::error::Error;
use crate::ids::ObjectId;

impl PrivateRepo {
    /// Points every ref of `updates`, each named once, at its object, creating or overwriting
    /// it, in one transaction: all of them move or none does.
    ///
    /// # Errors
    ///
    /// Returns an error when git refuses the transaction, as for an object that is not here.
    pub(crate) fn update_refs(&self, updates: &[(String, ObjectId)]) -> Result<(), Error> {
        self.repo().git.update_refs(self.place(), updates)
    }

    /// Deletes every ref of `names` that exists, in one transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when git refuses the transaction.
    pub(crate) fn delete_refs(&self, names: &[String]) -> Result<(), Error> {
        self.repo().git.delete_refs(self.place(), names)
    }
}
