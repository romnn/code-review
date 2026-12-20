import { formatPrice } from "./money";
import type { CartLine, Coupon } from "./types";

export const FREE_SHIPPING_CENTS = 6000;

export function subtotal(lines: CartLine[]): number {
  return lines.reduce((sum, line) => sum + line.unitCents * line.quantity, 0);
}

export function discount(lines: CartLine[], coupon: Coupon | null): number {
  if (!coupon) return 0;
  const eligible = lines.filter(
    (line) => coupon.skus.length === 0 || coupon.skus.includes(line.sku),
  );
  const base = subtotal(eligible);
  return coupon.kind === "percent"
    ? Math.round((base * coupon.value) / 100)
    : Math.min(base, coupon.value);
}

export function shipping(total: number, country: string): number {
  if (total >= FREE_SHIPPING_CENTS) return 0;
  return country === "DE" ? 495 : 1290;
}

export function summary(lines: CartLine[], coupon: Coupon | null, country: string): string {
  const total = subtotal(lines) - discount(lines, coupon);
  return `${formatPrice(total)} + ${formatPrice(shipping(total, country))} shipping`;
}
