use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// A seat held for a passenger until it is paid for or the hold runs out.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Booking {
    pub id: u64,
    /// Who holds the seat, which may be an agent booking for the passenger.
    #[serde(rename = "user_id")]
    pub holder_id: u64,
    pub flight: String,
    pub seat: String,
    #[serde(with = "time::serde::rfc3339")]
    pub held_until: OffsetDateTime,
}

impl Booking {
    /// Whether the hold has run out at `now`.
    pub fn expired(&self, now: OffsetDateTime) -> bool {
        now >= self.held_until
    }

    /// Whether `user` may change or cancel this booking.
    pub fn editable_by(&self, user: u64) -> bool {
        self.holder_id == user
    }
}

/// The bookings `user` holds on `flight`.
pub fn held_by(bookings: &[Booking], user: u64, flight: &str) -> Vec<&Booking> {
    bookings
        .iter()
        .filter(|booking| booking.holder_id == user && booking.flight == flight)
        .collect()
}
