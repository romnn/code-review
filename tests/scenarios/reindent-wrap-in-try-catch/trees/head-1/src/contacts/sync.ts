import { db } from "./db";
import { fetchRemoteContacts, type RemoteContact } from "./remote";

export interface SyncResult {
  created: number;
  updated: number;
  failed: string[];
}

export async function syncContacts(accountId: string): Promise<SyncResult> {
  const result: SyncResult = { created: 0, updated: 0, failed: [] };
  const remote: RemoteContact[] = await fetchRemoteContacts(accountId);
  for (const contact of remote) {
    try {
      const existing = await db.contacts.findByRemoteId(accountId, contact.id);
      if (existing) {
        await db.contacts.update(existing.id, { name: contact.name, email: contact.email });
        result.updated += 1;
      } else {
        await db.contacts.insert({ accountId, remoteId: contact.id, name: contact.name, email: contact.email });
        result.created += 1;
      }
    } catch (error) {
      result.failed.push(contact.id);
    }
  }
  return result;
}
