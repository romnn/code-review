import { db } from "./db";
import { fetchRemoteContacts, type RemoteContact } from "./remote";

export interface SyncResult {
  created: number;
  updated: number;
}

export async function syncContacts(accountId: string): Promise<SyncResult> {
  const result: SyncResult = { created: 0, updated: 0 };
  const remote: RemoteContact[] = await fetchRemoteContacts(accountId);
  for (const contact of remote) {
    const existing = await db.contacts.findByRemoteId(accountId, contact.id);
    if (existing) {
      await db.contacts.update(existing.id, { name: contact.name, email: contact.email });
      result.updated += 1;
    } else {
      await db.contacts.insert({ accountId, remoteId: contact.id, name: contact.name, email: contact.email });
      result.created += 1;
    }
  }
  return result;
}
