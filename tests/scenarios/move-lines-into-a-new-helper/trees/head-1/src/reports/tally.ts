import type { Order, OrderLine } from "./orders";

export interface DailyTally {
  day: string;
  orders: number;
  revenueCents: number;
  refundedCents: number;
  topSku: string | null;
}

export function tallyDay(day: string, orders: Order[]): DailyTally {
  const tally: DailyTally = { day, orders: 0, revenueCents: 0, refundedCents: 0, topSku: null };
  const unitsBySku = new Map<string, number>();
  for (const order of orders) {
    if (order.placedAt.slice(0, 10) !== day) {
      continue;
    }
    tally.orders += 1;
    for (const line of order.lines) {
      addLine(tally, unitsBySku, line);
    }
  }
  let best = 0;
  for (const [sku, units] of unitsBySku) {
    if (units > best) {
      best = units;
      tally.topSku = sku;
    }
  }
  return tally;
}

function addLine(tally: DailyTally, unitsBySku: Map<string, number>, line: OrderLine): void {
  const cents = line.unitCents * line.quantity;
  if (line.refunded) {
    tally.refundedCents += cents;
  } else {
    tally.revenueCents += cents;
  }
  unitsBySku.set(line.sku, (unitsBySku.get(line.sku) ?? 0) + line.quantity);
}
