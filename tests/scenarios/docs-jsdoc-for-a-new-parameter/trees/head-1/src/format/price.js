/**
 * Formats an amount of minor units as a price for display.
 *
 * @param {number} cents The amount in minor units.
 * @param {string} currency The ISO 4217 code of its currency.
 * @param {string} [locale="en-GB"] The locale whose conventions it follows.
 * @returns {string} The price, such as `€12.50` or `12,50 €`.
 */
export function formatPrice(cents, currency, locale = "en-GB") {
  return new Intl.NumberFormat(locale, { style: "currency", currency }).format(cents / 100);
}
