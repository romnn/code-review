# Running the importer

The importer reads bank statements from the inbox folder and books each payment against
its invoice.

## Installing

Download the archive for your platform, unpack it, and put `importer` on your `PATH`.
It needs read access to the inbox and a database account that may write payments.

## Configuring

Copy `importer.example.toml` to `importer.toml` and set the inbox folder and the database
URL. Every other setting has a default that suits a single office.

## Troubleshooting

If a payment stays unbooked, look for it in `inbox/unmatched/`. The importer moves a
statement line there when no open invoice carries its reference or its amount differs.

If the importer stops at start-up, run it with `--check` to test the configuration and the
database account without reading the inbox.

## FAQ

**Can two importers share one inbox?** No. Each takes a lock on the inbox while it runs,
and a second one waits for the first to finish.

**Which formats does it read?** CAMT.053 and MT940. Other formats are skipped and moved
to `inbox/unread/`.
