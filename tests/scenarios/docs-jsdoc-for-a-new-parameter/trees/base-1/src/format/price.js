/**
 * Formats an amount of minor units as a price for display.
 *
 * @param {number} cents The amount in minor units.
 * @param {string} currency The ISO 4217 code of its currency.
 * @returns {string} The price, such as `€12.50`.
 */
export function formatPrice(cents, currency) {
  return new Intl.NumberFormat("en-GB", { style: "currency", currency }).format(cents / 100);
}
