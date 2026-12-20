import { http } from "../http";
import type { Invoice, InvoiceLine, InvoiceStatus } from "./types";

const CACHE_TTL_MS = 30_000;
const cache = new Map<string, { at: number; invoice: Invoice }>();

export async function fetchInvoice(id: string): Promise<Invoice> {
  const hit = cache.get(id);
  if (hit && Date.now() - hit.at < CACHE_TTL_MS) {
    return hit.invoice;
  }
  const invoice = await http.get<Invoice>(`/invoices/${encodeURIComponent(id)}`);
  cache.set(id, { at: Date.now(), invoice });
  return invoice;
}

export async function invoiceTotal(id: string): Promise<number> {
  const invoice = await fetchInvoice(id);
  return invoice.lines.reduce((sum: number, line: InvoiceLine) => sum + line.amount, 0);
}

export async function isOverdue(id: string, now = new Date()): Promise<boolean> {
  const invoice = await fetchInvoice(id);
  return invoice.status !== "paid" && new Date(invoice.dueAt) < now;
}

export async function markPaid(id: string): Promise<InvoiceStatus> {
  const invoice = await fetchInvoice(id);
  if (invoice.status === "paid") {
    return invoice.status;
  }
  await http.post(`/invoices/${encodeURIComponent(id)}/payments`, { amount: invoice.balance });
  cache.delete(id);
  return "paid";
}

export async function overdueInvoices(ids: string[]): Promise<Invoice[]> {
  const invoices = await Promise.all(ids.map((id) => fetchInvoice(id)));
  return invoices.filter((invoice) => invoice.status === "overdue");
}
