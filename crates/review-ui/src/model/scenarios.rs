//! The scenarios under `tests/scenarios/`, opened in the model as the apps open them: the rows
//! of each changed file keep the layout laws of PLAN.md's visual grammar and show what the
//! scenario wants shown.

use std::collections::BTreeMap;
use std::path::Path;

use indoc::formatdoc;
use review_core::demo::{DemoPaths, DemoRequest, prepare};
use review_core::{Review, RevisionNumber, Standing};

use super::tests::{Host, fixed_window, lay_out, layout_frame, settings};
use super::{Action, Model};
use crate::config::{Approved, DiffLayout, DiffView};
use crate::frame::{Geometry, Heights, List};
use crate::paint::code::{At, Cap, Frame, code_cell, frame, hunk_tone};
use crate::paint::{HunkTone, Palette};
use crate::rows::RowKind;
use crate::rows::readability::laws::broken_laws;
use crate::rows::readability::spelled_row;
use crate::rows::{Badge, Body, RowKind};
use crate::text::Column;

/// The scenarios' directory, at the workspace's root.
const DIRECTORY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/scenarios");

/// A scenario and what each of its revisions, in order, shows that its `want` asks for,
/// beyond the laws.
struct Scenario {
    name: &'static str,
    revisions: &'static [fn(&mut Shown)],
}

/// Every scenario.
const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "data-csv-rows-updated",
        // Each changed row marks only its changed fields.
        revisions: &[|shown| {
            shown.shows(
                "data/vat_rates.csv",
                &[
                    "~ IE,23,13.5,4.8,{2024}[2025]-01-01",
                    "- SE,25,[12],6,",
                    "+ SE,25,[6],6,",
                ],
            );
        }],
    },
    Scenario {
        name: "delete-a-whole-file",
        // The deleted file shows whole beside the two changed lines of its importer.
        revisions: &[|shown| {
            shown.shows(
                "shop/orders/__init__.py",
                &[
                    "- from shop.orders.legacy import import_legacy",
                    r#"__all__ = ["Order", "OrderLine"{, "import_legacy"}]"#,
                ],
            );
            shown.shows(
                "shop/orders/legacy.py",
                &["- def import_legacy(path: str) -> list[Order]:"],
            );
            shown.lacks("shop/orders/legacy.py", &["+ ", "~ "]);
        }],
    },
    Scenario {
        name: "delete-an-unused-function",
        // One function removed whole, nothing else changed.
        revisions: &[|shown| {
            let path = "src/parser.rs";
            shown.shows(
                path,
                &[
                    "- #[allow(dead_code)]",
                    "- fn expression_left_to_right(tokens: &mut Tokens)",
                ],
            );
            shown.lacks(path, &["+ ", "~ "]);
        }],
    },
    Scenario {
        name: "docs-comment-corrected",
        // One comment line with its number marked.
        revisions: &[|shown| {
            shown.shows(
                "billing/schedule.py",
                &["~ # Invoices fall due {30}[14] days after they are issued"],
            );
        }],
    },
    Scenario {
        name: "docs-commented-out-code-removed",
        // Only removed comment lines; no live code changes.
        revisions: &[|shown| {
            let path = "billing/nightly.go";
            shown.shows(path, &["- \t\t// for _, subscription := range due {"]);
            shown.lacks(path, &["+ ", "~ "]);
        }],
    },
    Scenario {
        name: "docs-doc-comment-rewrapped",
        // The rewrapped comment shows once, in its new wrapping, only its changed words marked.
        revisions: &[|shown| {
            let path = "src/limiter.rs";
            shown.shows_rows(
                path,
                &[
                    "~ /// A token bucket that allows bursts of up to `capacity`",
                    "~ /// requests and refills at `rate` tokens per second, so a",
                    "~ /// client that stays under its rate is never throttled,",
                    "~ /// while one that sends a burst after {a quiet}[an idle] period gets",
                    "~ /// as many requests through as it saved up.",
                ],
            );
            shown.lacks(path, &["- ", "+ "]);
        }],
    },
    Scenario {
        name: "docs-jsdoc-for-a-new-parameter",
        // The new `@param`, the added words, the parameter and its use stand out.
        revisions: &[|shown| {
            shown.shows(
                "src/format/price.js",
                &[
                    r#"+  * @param {string} [locale="en-GB"]"#,
                    "`€12.50`[ or `12,50 €`].",
                    r#"currency[, locale = "en-GB"]) {"#,
                    r#"Intl.NumberFormat({"en-GB"}[locale],"#,
                ],
            );
        }],
    },
    Scenario {
        name: "docs-paragraph-rewrapped",
        // The rewrapped paragraph shows once, in its new wrapping, only its changed words
        // marked, though one stood at a line break.
        revisions: &[|shown| {
            let path = "README.md";
            shown.shows_rows(
                path,
                &[
                    "~ harborlog keeps a log of every vessel that enters or leaves a",
                    "~ harbor, from the AIS messages the harbor's receiver picks up, and",
                    "~ answers questions such as which vessels were moored on a given",
                    "~ night or how long a vessel stayed. It stores the log in a single",
                    "~ SQLite file, so a {harbor office}[harbormaster] can back it up by \
                     copying one file.",
                ],
            );
            shown.lacks(path, &["- ", "+ "]);
        }],
    },
    Scenario {
        name: "docs-todo-done",
        // The removed TODO sits right above the line that answers it.
        revisions: &[|shown| {
            shown.shows(
                "src/net/retry.ts",
                &[
                    "-       // TODO: add jitter",
                    "~       await sleep([Math.random() * ]options.baseDelayMs",
                ],
            );
        }],
    },
    Scenario {
        name: "format-black-with-one-edit",
        // The new default stands out; black's quotes and wrap read quiet.
        revisions: &[|shown| {
            let path = "feeds/fetch.py";
            shown.shows(
                path,
                &[
                    "~ def stale(fetched_at: datetime, max_age_minutes: int = {30}[15]) -> bool:",
                    "≈     client: httpx.Client, url: str, etag: str | None = None, timeout: float = 10.0",
                    r#"≈     headers = {"Accept": "application/atom+xml, application/rss+xml"}"#,
                    r#"≈         headers["If-None-Match"] = etag"#,
                    r#"≈         log.debug("feed %s unchanged", url)"#,
                    r#"≈     return response.content, response.headers.get("ETag")"#,
                ],
            );
            shown.lacks(path, &["- ", "+ "]);
        }],
    },
    Scenario {
        name: "format-gofmt-realigns-a-struct",
        // The new field and its default stand out; the re-aligned lines read quiet.
        revisions: &[|shown| {
            let path = "config/settings.go";
            shown.shows(
                path,
                &[
                    "+ \tMaxRecipientsPerMail int",
                    "+ \t\tMaxRecipientsPerMail: 100,",
                    "≈ \tListen               string",
                    "≈ \t\tReadTimeout:          time.Minute,",
                ],
            );
            shown.lacks(path, &["~ "]);
        }],
    },
    Scenario {
        name: "format-json-reindented-with-one-edit",
        // The tier stands out; every re-indented line shows quiet.
        revisions: &[|shown| {
            shown.shows(
                "tests/fixtures/order.json",
                &[
                    r#"-     "tier": "[standard]""#,
                    r#"+         "tier": "[gold]""#,
                    r#"≈     "customer": {"#,
                    r#"≈         { "sku": "TEA-ASSAM-250", "quantity": 2, "unitCents": 899 },"#,
                ],
            );
        }],
    },
    Scenario {
        name: "format-line-width",
        // The real edit shows; the re-wraps fold to rules that say what they hide.
        revisions: &[|shown| {
            shown.shows("rustfmt.toml", &["~ max_width = {100}[80]"]);
            shown.folds("src/report.rs", "reformatted only · auto-approved");
        }],
    },
    Scenario {
        name: "format-prettier-with-one-edit",
        // The threshold stands out; prettier's quotes are not marked, and its semicolons and
        // parentheses still show as edits (#297).
        revisions: &[|shown| {
            let path = "src/cart/pricing.ts";
            shown.shows(
                path,
                &[
                    "~ export const FREE_SHIPPING_CENTS = {5000}[6000;]",
                    r#"~ import { formatPrice } from "./money"[;]"#,
                    r#"~   return country === "DE" ? 495 : 1290[;]"#,
                    r#"~   return coupon.kind === "percent""#,
                    "~     [(]line[)] => coupon.skus.length === 0 || coupon.skus.includes(line.sku)",
                    "~     ? Math.round([(]base * coupon.value[)] / 100)",
                ],
            );
            shown.lacks(path, &["- ", "+ "]);
        }],
    },
    Scenario {
        name: "format-taplo-aligns-keys",
        // tokio's new feature stands out; every aligned key shows quiet.
        revisions: &[|shown| {
            shown.shows(
                "Cargo.toml",
                &[
                    r#""time"[, "signal"]] }"#,
                    r#"≈ name        = "tidewatch""#,
                    r#"≈ chrono    = { version = "0.4""#,
                ],
            );
        }],
    },
    Scenario {
        name: "function-rewritten-after-review",
        revisions: &[
            // Everything was accepted, so the loop's edits fold.
            |shown| shown.folds("src/summary.rs", "accepted"),
            // The rewritten loop shows against what was accepted.
            |shown| {
                shown.shows(
                    "src/summary.rs",
                    &["[let Some(]temperature", "[match station.classify_wind(]"],
                );
            },
        ],
    },
    Scenario {
        name: "generated-client-from-its-spec",
        // The spec's changes show; the generated client is set apart.
        revisions: &[|shown| {
            shown.shows(
                "api/shipments.yaml",
                &[
                    "~   version: 1.{2}[3].0",
                    "delivered[, returned]]",
                    "+         returnedAt:",
                ],
            );
            shown.hides(
                "src/generated/shipments.ts",
                &["L7–8 · generated · 1 line → 2 lines hidden"],
            );
        }],
    },
    Scenario {
        name: "generated-lockfile-with-its-manifest",
        // The manifest's change shows; the lockfile reads as its packages' version moves, and
        // a package's row shows its text, which nothing marked.
        revisions: &[|shown| {
            shown.shows("Cargo.toml", &[r#"~ serde_json = "1.0.{133}[135]""#]);
            shown.lists(
                "Cargo.lock",
                RowKind::Package,
                &["serde 1.0.216 → 1.0.217", "serde_json 1.0.133 → 1.0.135"],
            );
            shown.reveals(
                "Cargo.lock",
                "serde 1.0.216 → 1.0.217",
                &[r#"~ version = "1.0.{216}[217]""#],
            );
        }],
    },
    Scenario {
        name: "generated-snapshot-with-its-code",
        // The new `writeln!` shows; the snapshot is set apart.
        revisions: &[|shown| {
            shown.shows(
                "src/render.rs",
                &[r#"+     writeln!(out, "{:<20} {:>19}", "Due", invoice.due)"#],
            );
            shown.hides(
                "src/snapshots/render__invoice.snap",
                &["L14 · snapshot · 1 added line hidden"],
            );
        }],
    },
    Scenario {
        name: "move-a-config-section",
        // One move, a note at each end, and nothing in it to review.
        revisions: &[|shown| {
            let path = "config/ledger.yaml";
            shown.shows(
                path,
                &[
                    "moved to lines 17–22 of this file",
                    "moved from lines 1–6 of this file",
                ],
            );
            shown.lacks(path, &["- logging", "+ logging"]);
        }],
    },
    Scenario {
        name: "move-a-function-into-a-class",
        // The body moves into the class with its one edit; the new signature shows apart.
        revisions: &[|shown| {
            shown.shows(
                "money/rates.py",
                &[
                    "moved with edits to lines 24–29 of this file",
                    "moved with edits from lines 8–13 of this file",
                    "converted = amount * [self.]rate[(currency)]",
                    "+     def convert(self, amount: Decimal, currency: str) -> Decimal:",
                ],
            );
        }],
    },
    Scenario {
        name: "move-a-section-with-an-edit",
        // The section moves with its one edit marked where it arrives.
        revisions: &[|shown| {
            let path = "docs/importer.md";
            shown.shows(
                path,
                &[
                    "moved with edits from lines 24–30 of this file",
                    "carries its reference[ or its amount differs].",
                    "moved with edits to lines 16–22 of this file",
                ],
            );
            shown.lacks(path, &["- ## Troubleshooting", "+ ## Troubleshooting"]);
        }],
    },
    Scenario {
        name: "move-an-entry-between-objects",
        // The entry leaves one object and arrives in the other with the same text.
        revisions: &[|shown| {
            shown.shows(
                "package.json",
                &[
                    r#"-     "vitest": "^3.0.4","#,
                    r#"~     "vite": "^6.0.7"[,]"#,
                    r#"+     "vitest": "^3.0.4""#,
                ],
            );
        }],
    },
    Scenario {
        name: "move-function-to-another-file",
        // The function moves between the files with nothing to review; the new `use` and
        // `mod` show.
        revisions: &[|shown| {
            shown.shows(
                "src/config.rs",
                &[
                    "+ use crate::units::parse_duration;",
                    "moved to src/units.rs:4–18",
                ],
            );
            shown.shows("src/units.rs", &["moved from src/config.rs:40–54"]);
            shown.lacks("src/units.rs", &["+ pub fn parse_duration"]);
            shown.shows("src/lib.rs", &["+ pub mod units;"]);
        }],
    },
    Scenario {
        name: "move-lines-into-a-new-helper",
        // The loop's body moves into the helper; the call and the signature show.
        revisions: &[|shown| {
            let path = "src/reports/tally.ts";
            shown.shows(
                path,
                &[
                    "moved to lines 34–40 of this file",
                    "moved from lines 20–26 of this file",
                    "+ function addLine(tally: DailyTally",
                ],
            );
            shown.lacks(path, &["- "]);
        }],
    },
    Scenario {
        name: "move-swap-two-functions",
        // One move, a note at each end, with its one edit where it arrives.
        revisions: &[|shown| {
            shown.shows(
                "billing/store.py",
                &["moved with edits from", "moved with edits to", "fh.flush()"],
            );
            shown.lacks("billing/store.py", &["- def save", "+ def save"]);
        }],
    },
    Scenario {
        name: "prose-paragraph-rewritten",
        // The old paragraph shows above the new one, sentences whole.
        revisions: &[|shown| {
            let path = "docs/returns.md";
            shown.shows(
                path,
                &[
                    "- [Refunds go back] to the card",
                    "+ [We refund you as soon as the carrier",
                ],
            );
            shown.lacks(path, &["~ "]);
        }],
    },
    Scenario {
        name: "reindent-into-a-go-closure",
        // The closure's lines stand out; the re-indented open and copy read quiet.
        revisions: &[|shown| {
            shown.shows(
                "upload/push.go",
                &[
                    "+ \t\terr := func() error {",
                    "+ \t\t\tdefer file.Close()",
                    "≈ \t\t\tfile, err := os.Open(path)",
                ],
            );
        }],
    },
    Scenario {
        name: "reindent-nest-list-items",
        // The added words stand out; the nested items mark only their new indentation.
        revisions: &[|shown| {
            shown.shows(
                "docs/release-checklist.md",
                &[
                    "release workflow{.}[, then check what it published:]",
                    "~ [  ]- Check that the Homebrew cask was updated.",
                ],
            );
        }],
    },
    Scenario {
        name: "reindent-nest-under-a-new-key",
        // The new key stands out; each moved setting marks only its new indentation.
        revisions: &[|shown| {
            shown.shows(
                "deploy/values.yaml",
                &[
                    "+ server:",
                    "~ [  ]port: 8080",
                    "~   [  ]- https://notes.example.com",
                ],
            );
        }],
    },
    Scenario {
        name: "reindent-under-a-python-with",
        // The `with` stands out; each line under it marks only its new indentation.
        revisions: &[|shown| {
            shown.shows(
                "auth/token_cache.py",
                &[
                    "+         with self._lock:",
                    "~         [    ]token, expires_at = self._tokens.get(",
                    "~         [    ]return token",
                ],
            );
        }],
    },
    Scenario {
        name: "reindent-unwrap-an-if",
        // The removed `if`, parameter and words stand out; the body reads quiet.
        revisions: &[|shown| {
            shown.shows(
                "src/metrics.rs",
                &[
                    "-     if config.enabled {",
                    "{config: &MetricsConfig, }registry",
                    "≈     let elapsed = started.elapsed().as_secs_f64();",
                ],
            );
        }],
    },
    Scenario {
        name: "reindent-wrap-in-if-let",
        // The new `if let` and the re-indented body read as one diff.
        revisions: &[|shown| {
            shown.shows("src/engine.rs", &["if let Some(ledger)", "≈ ", "~ "]);
        }],
    },
    Scenario {
        name: "reindent-wrap-in-try-catch",
        // The `try`, `catch` and new field stand out; the wrapped body reads quiet.
        revisions: &[|shown| {
            shown.shows(
                "src/contacts/sync.ts",
                &[
                    "+     try {",
                    "+     } catch (error) {",
                    "≈       const existing = await db.contacts.findByRemoteId(",
                    "updated: 0[, failed: []] };",
                ],
            );
        }],
    },
    Scenario {
        name: "rename-field-keeping-its-wire-name",
        // The field and its uses mark only the name; the kept wire name shows added above it.
        revisions: &[|shown| {
            shown.shows(
                "src/booking.rs",
                &[
                    r#"+     #[serde(rename = "user_id")]"#,
                    "~     pub {user_id}[holder_id]: u64,",
                    "self.{user_id}[holder_id] == user",
                    "booking.{user_id}[holder_id] == user",
                ],
            );
        }],
    },
    Scenario {
        name: "rename-file-with-one-edit",
        // One renamed file whose only change is the wait, the rest folded away.
        revisions: &[|shown| {
            let path = "internal/queue/consumer.go";
            shown.shows(path, &["renamed from internal/queue/worker.go"]);
            // Go indents with tabs, so the rows are matched past them.
            shown.shows(
                path,
                &[
                    "time.[Sleep](w.backoff << attempt)",
                    "[case <-]time.[After](w.backoff << attempt)[:]",
                    "unchanged lines",
                ],
            );
        }],
    },
    Scenario {
        name: "rename-function-and-its-callers",
        // Every changed line shows once, marking only the name.
        revisions: &[|shown| {
            let path = "src/invoices/api.ts";
            shown.shows(
                path,
                &[
                    "~ export async function {fetchInvoice}[loadInvoice]",
                    "~   const invoice = await {fetchInvoice}[loadInvoice](id);",
                    "=> {fetchInvoice}[loadInvoice](id)",
                ],
            );
            shown.lacks(path, &["- ", "+ "]);
        }],
    },
    Scenario {
        name: "rename-key-in-a-config",
        // Each key shows under its parent with only its name marked.
        revisions: &[|shown| {
            shown.shows(
                "deploy/values.yaml",
                &[
                    "-   [maxRetries]: 5",
                    "+   [deliveryAttempts]: 5",
                    "+   [requestAttempts]: 3",
                ],
            );
        }],
    },
    Scenario {
        name: "rename-module-and-its-imports",
        // The moved module has nothing to review; each import marks only the package.
        revisions: &[|shown| {
            let module = "shop/calendar/business_days.py";
            shown.shows(module, &["renamed from shop/utils/business_days.py"]);
            shown.lacks(module, &["- ", "+ ", "~ "]);
            for importer in ["shop/orders/delivery.py", "shop/reports/late_orders.py"] {
                shown.shows(
                    importer,
                    &["~ from shop.{utils}[calendar].business_days import"],
                );
            }
        }],
    },
    Scenario {
        name: "reopened-step-beside-a-new-one",
        revisions: &[
            // The accepted pin folds.
            |shown| shown.folds("docs/release.md", "accepted"),
            // The new sentence and the reopened pin both show, the lines between them whole.
            |shown| {
                shown.shows(
                    "docs/release.md",
                    &[
                        "Write the version down",
                        "## 3. Pin the toolchain",
                        "channel = ",
                    ],
                );
            },
        ],
    },
    Scenario {
        name: "revisions-approved-then-moved",
        revisions: &[
            // Both new files were accepted.
            |shown| shown.folds("src/format.ts", "accepted"),
            // The changed import shows; the moved file is reviewed again (#305).
            |shown| {
                shown.shows(
                    "src/player.ts",
                    &[r#"~ import { formatDuration } from "./{format}[time/duration]";"#],
                );
                shown.heads("src/time/duration.ts", "no sure match to revision 1");
            },
        ],
    },
    Scenario {
        name: "revisions-approved-then-one-line-changed",
        revisions: &[
            |shown| shown.folds("sensors/alerts.py", "accepted"),
            // Only the changed condition shows, against what was accepted.
            |shown| {
                shown.shows(
                    "sensors/alerts.py",
                    &["~         if reading.humidity >[=] max_humidity:"],
                );
            },
        ],
    },
    Scenario {
        name: "revisions-approved-then-reformatted",
        revisions: &[
            |shown| shown.folds("src/quota.rs", "accepted"),
            // The reformatted method still reads as accepted.
            |shown| shown.folds("src/quota.rs", "reformatted since revision 1 · accepted"),
        ],
    },
    Scenario {
        name: "revisions-rebased-onto-a-new-base",
        revisions: &[
            |shown| shown.folds("health/check.go", "accepted"),
            // The rebase keeps the check accepted, and the base's own change is no part of it.
            |shown| shown.folds("health/check.go", "accepted"),
        ],
    },
    Scenario {
        name: "rewritten-chain-under-new-binding",
        // The rewritten statement reads as re-indented and edited lines.
        revisions: &[|shown| {
            shown.shows("src/catalogue.rs", &["let [response] =", "≈ ", "~ "]);
        }],
    },
    Scenario {
        name: "size-empty-file-added",
        // The new file says it is empty.
        revisions: &[|shown| shown.shows("shop/py.typed", &["empty file added"])],
    },
    Scenario {
        name: "size-new-long-file",
        // The new file shows whole, added.
        revisions: &[|shown| {
            let path = "phone/countries.py";
            shown.shows(
                path,
                &[
                    r#"+     "C000": ("Country C000", "+100"),"#,
                    "+ def calling_code(code: str) -> str:",
                ],
            );
            shown.lacks(path, &["- ", "~ ", "≈ "]);
        }],
    },
    Scenario {
        name: "size-one-change-in-a-long-file",
        // The one row shows with its neighbors; the rest folds.
        revisions: &[|shown| {
            shown.shows(
                "data/accounts.csv",
                &[
                    "── 589 unchanged lines",
                    "~ 6900,Account 6900[ (closed)],asset,6800",
                ],
            );
        }],
    },
    Scenario {
        name: "size-one-long-line",
        // Both changed values are marked on the long line.
        revisions: &[|shown| {
            shown.shows(
                "public/tiles/manifest.json",
                &[
                    r#"+ {"name":"atlas-tiles","version":"4.2.[1]""#,
                    r#""etag":"[12002003b]""#,
                ],
            );
        }],
    },
    Scenario {
        name: "template-block-added",
        // The new block's three lines show inside the row; the page around is unchanged.
        revisions: &[|shown| {
            shown.shows(
                "templates/order.html.j2",
                &[
                    "+     {% if line.discount %}",
                    r#"+     <td class="discount">"#,
                    "+     {% endif %}",
                ],
            );
        }],
    },
    Scenario {
        name: "whitespace-in-a-shell-script",
        // A change alone in its display hunk keeps the header that says what kind it is.
        revisions: &[|shown| {
            shown.heads(
                "scripts/backup.sh",
                "whitespace changed · not proven equivalent",
            );
        }],
    },
];

/// Every revision of every scenario keeps the layout laws in every changed file and shows
/// what the scenario asks of it; one report names every failure.
#[test]
fn every_scenario_keeps_the_layout_laws() {
    let mut names: Vec<String> = std::fs::read_dir(DIRECTORY)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let listed: Vec<&str> = SCENARIOS.iter().map(|scenario| scenario.name).collect();
    assert_eq!(names, listed, "every scenario is listed, in order");

    let failures: Vec<String> = SCENARIOS.iter().flat_map(checked).collect();
    let (count, failures) = (failures.len(), failures.join("\n\n"));
    assert!(
        count == 0,
        "{}",
        formatdoc! {"
            {count} failures:

            {failures}"}
    );
}

/// Builds each revision of every scenario on a demo of its own under `target/scenarios/`, in
/// `<scenario>/<revision>/repo` and `data` beside it, which `scripts/qa/sweep.sh` opens in the
/// apps as the range `main..feature`.
#[test]
#[ignore = "exports the scenarios for scripts/qa/sweep.sh"]
fn export_every_scenario() {
    let target = std::fs::canonicalize(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target"))
        .unwrap()
        .join("scenarios");
    for scenario in SCENARIOS {
        let fixture = Path::new(DIRECTORY).join(scenario.name);
        for index in 0..scenario.revisions.len() {
            let number = RevisionNumber::new(u32::try_from(index + 1).unwrap()).unwrap();
            let paths = DemoPaths::under(&target.join(scenario.name).join(number.to_string()));
            prepare(&paths, &fixture, DemoRequest::Fresh).unwrap();
            prepare(&paths, &fixture, DemoRequest::UpTo(number)).unwrap();
        }
    }
}

/// What fails in `scenario`: each revision opened in turn on one demo, so revision 1's marks
/// carry over as they do in the apps, and then that it has no revision more.
fn checked(scenario: &Scenario) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let paths = DemoPaths::under(dir.path());
    let fixture = Path::new(DIRECTORY).join(scenario.name);
    let mut failures = Vec::new();
    for (index, expected) in scenario.revisions.iter().enumerate() {
        let number = RevisionNumber::new(u32::try_from(index + 1).unwrap()).unwrap();
        let place = format!("{} r{number}", scenario.name);
        let request = match index {
            0 => DemoRequest::Fresh,
            _ => DemoRequest::UpTo(number),
        };
        match prepare(&paths, &fixture, request) {
            Ok(review) => {
                let mut shown = opened(review, place);
                expected(&mut shown);
                failures.extend(shown.failures);
            }
            Err(err) => {
                failures.push(format!("{place} does not build: {err}"));
                return failures;
            }
        }
    }
    let count = scenario.revisions.len();
    let beyond = RevisionNumber::new(u32::try_from(count + 1).unwrap()).unwrap();
    match prepare(&paths, &fixture, DemoRequest::UpTo(beyond)) {
        Err(review_core::Error::NoDemoRevision { revisions, .. }) if revisions == count => {}
        Ok(_) => failures.push(format!(
            "{} has a revision {beyond} its list leaves out",
            scenario.name
        )),
        Err(err) => failures.push(format!("{} r{beyond}: {err}", scenario.name)),
    }
    failures
}

/// A row of a file's diff: what it is, and it spelled out.
struct ShownRow {
    kind: RowKind,
    text: String,
}

/// One revision of a scenario as the model shows it, file by file, and what failed in it.
struct Shown {
    place: String,
    files: BTreeMap<String, Vec<ShownRow>>,
    failures: Vec<String>,
    /// The window the rows were taken in, which the checks that act on it drive further.
    host: Host,
}

/// Opens `review`, the revision `place` names, as the apps do, in the hunks view, unified, and
/// shows each changed file's diff in turn once its texts and highlights are in, failing each
/// file that shows no hunk or breaks a layout law.
fn opened(review: Review, place: String) -> Shown {
    let mut settings = settings();
    settings.appearance.applied.view = DiffView::Hunks;
    settings.appearance.applied.layout = DiffLayout::Unified;
    let mut host = Host::open_with(review, settings);
    let paths: Vec<String> = host
        .model()
        .view()
        .map(|view| view.files().into_iter().map(|file| file.path).collect())
        .unwrap_or_default();
    let mut failures = Vec::new();
    let mut files = BTreeMap::new();
    if paths.is_empty() {
        failures.push(format!("{place}: changes no file"));
    }
    for path in paths {
        host.update(|model| model.show_file(&path));
        host.settle();
        let layout = &host.model().rows;
        let rows = shown_rows(layout);
        let showing = layout.files.first().map(|section| section.path.as_str());
        // A data view's rows belong to no hunk; its entries are where the keys stop.
        let stops = layout
            .data
            .as_ref()
            .is_some_and(|data| !data.stops.is_empty());
        if showing != Some(path.as_str())
            || !(stops || layout.all_rows().iter().any(|row| row.hunk.is_some()))
        {
            failures.push(format!("{place}: {path} shows no hunk of its own"));
        }
        let broken = broken_laws(layout);
        if !broken.is_empty() {
            let (broken, rows) = (broken.join("\n"), numbered(&rows));
            failures.push(formatdoc! {"
                {place}: {path} breaks the layout laws:
                {broken}
                {rows}"});
        }
        files.insert(path, rows);
    }
    Shown {
        place,
        files,
        failures,
        host,
    }
}

/// Every row `layout` shows, spelled out.
fn shown_rows(layout: &crate::rows::Layout) -> Vec<ShownRow> {
    layout
        .all_rows()
        .iter()
        .map(|row| ShownRow {
            kind: row.kind(),
            text: spelled_row(row),
        })
        .collect()
}

impl Shown {
    /// Records `failure` of this revision.
    fn fail(&mut self, failure: &str) {
        self.failures.push(format!("{}: {failure}", self.place));
    }

    /// Records a failure unless some row of `path` that `matches` accepts exists, naming the
    /// row `wanted` for the failure.
    fn expect(&mut self, path: &str, wanted: &str, matches: impl Fn(&ShownRow) -> bool) {
        let failure = match self.files.get(path) {
            Some(rows) if rows.iter().any(matches) => return,
            Some(rows) => formatdoc! {"
                {path} shows no {wanted}:
                {}", numbered(rows)},
            None => format!("{path} is not among the changed files"),
        };
        self.fail(&failure);
    }

    /// Expects rows of `path` holding each of `wanted`.
    fn shows(&mut self, path: &str, wanted: &[&str]) {
        for text in wanted {
            self.expect(path, &format!("row holding {text:?}"), |row| {
                row.text.contains(text)
            });
        }
    }

    /// Expects consecutive rows of `path` that read `wanted`, each whole.
    fn shows_rows(&mut self, path: &str, wanted: &[&str]) {
        let failure = match self.files.get(path) {
            Some(rows)
                if rows.windows(wanted.len()).any(|run| {
                    run.iter()
                        .map(|row| row.text.as_str())
                        .eq(wanted.iter().copied())
                }) =>
            {
                return;
            }
            Some(rows) => formatdoc! {"
                {path} shows no rows reading {wanted:#?}:
                {}", numbered(rows)},
            None => format!("{path} is not among the changed files"),
        };
        self.fail(&failure);
    }

    /// Expects a folded unit's rule in `path` whose label holds `label`.
    fn folds(&mut self, path: &str, label: &str) {
        self.expect(path, &format!("fold row saying {label:?}"), |row| {
            row.kind == RowKind::Fold && row.text.contains(label)
        });
    }

    /// Expects `path` to show nothing but a rule for each of its changes, after the empty row
    /// a single file's diff starts with: one row holding each of `labels`, in order.
    fn hides(&mut self, path: &str, labels: &[&str]) {
        self.lists(path, RowKind::Fold, labels);
    }

    /// Expects `path` to show nothing but rows of `kind`, after the empty row a single file's
    /// diff starts with: one holding each of `labels`, in order.
    fn lists(&mut self, path: &str, kind: RowKind, labels: &[&str]) {
        let failure = match self.files.get(path) {
            Some(rows)
                if rows.first().is_some_and(|row| row.kind == RowKind::Spacer)
                    && rows.len() == labels.len() + 1
                    && rows
                        .iter()
                        .skip(1)
                        .zip(labels)
                        .all(|(row, label)| row.kind == kind && row.text.contains(label)) =>
            {
                return;
            }
            Some(rows) => formatdoc! {"
                {path} shows more than a row of {kind:?} each saying {labels:?}:
                {}", numbered(rows)},
            None => format!("{path} is not among the changed files"),
        };
        self.fail(&failure);
    }

    /// Expects Enter on the row of `path`'s data view holding `row` to show `path`'s text, a
    /// hunk selected among rows holding each of `wanted`, and to mark nothing.
    fn reveals(&mut self, path: &str, row: &str, wanted: &[&str]) {
        let host = &mut self.host;
        host.update(|model| model.show_file(path));
        host.settle();
        host.present_current();
        host.dispatch(Action::FocusDiff);
        lay_out(host);
        let entry = {
            let layout = &host.model().rows;
            let rows = layout.all_rows();
            layout.data.as_ref().and_then(|data| {
                data.stops
                    .iter()
                    .find(|stop| {
                        rows.get(stop.row)
                            .is_some_and(|shown| spelled_row(shown).contains(row))
                    })
                    .map(|stop| stop.entry)
            })
        };
        let Some(entry) = entry else {
            let rows = numbered(&shown_rows(&host.model().rows));
            self.fail(&formatdoc! {"
                {path} has no data view row holding {row:?}:
                {rows}"});
            return;
        };
        host.update(|model| model.select_entry(entry));
        host.present_current();
        host.dispatch(Action::Activate);
        host.settle();
        lay_out(host);
        let model = host.model();
        let rows = shown_rows(&model.rows);
        let marked = model.view().is_some_and(|view| {
            view.units_of_file(path)
                .iter()
                .any(|&unit| view.standing(unit).ok() != Some(Standing::Open))
        });
        let missing: Vec<&&str> = wanted
            .iter()
            .filter(|text| !rows.iter().any(|shown| shown.text.contains(**text)))
            .collect();
        let failure = if model.shows_data() || model.hunk().is_none() || !missing.is_empty() {
            formatdoc! {"
                Enter on {row:?} in {path} shows no hunk among rows holding {missing:?}:
                {}", numbered(&rows)}
        } else if marked || !model.pending.is_empty() {
            format!("Enter on {row:?} in {path} marked a hunk")
        } else {
            return;
        };
        self.fail(&failure);
    }

    /// Expects a unit's header in `path` that holds `text`.
    fn heads(&mut self, path: &str, text: &str) {
        self.expect(path, &format!("header saying {text:?}"), |row| {
            row.kind == RowKind::Header && row.text.contains(text)
        });
    }

    /// Expects no row of `path` to start with any of `unwanted`.
    fn lacks(&mut self, path: &str, unwanted: &[&str]) {
        let Some(rows) = self.files.get(path) else {
            self.fail(&format!("{path} is not among the changed files"));
            return;
        };
        let failures: Vec<String> = unwanted
            .iter()
            .filter(|text| rows.iter().any(|row| row.text.starts_with(*text)))
            .map(|text| {
                formatdoc! {"
                    {path} shows rows starting {text:?}:
                    {}", numbered(rows)}
            })
            .collect();
        for failure in failures {
            self.fail(&failure);
        }
    }
}

/// `rows`, each after its index.
fn numbered(rows: &[ShownRow]) -> String {
    rows.iter()
        .enumerate()
        .map(|(index, row)| format!("{index:4} {}", row.text))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The block of one rewritten statement in `rewritten-chain-under-new-binding`, eight hunks
/// edited and approved automatically in turn, and the loop of `function-rewritten-after-review`
/// at revision 2, six hunks changed since review, new and approved automatically.
const BLOCKS: [Block; 2] = [
    Block {
        scenario: "rewritten-chain-under-new-binding",
        revision: 1,
        path: "src/catalogue.rs",
    },
    Block {
        scenario: "function-rewritten-after-review",
        revision: 2,
        path: "src/summary.rs",
    },
];

/// A file of a scenario's revision whose diff reads as one block of several hunks.
struct Block {
    scenario: &'static str,
    revision: u32,
    path: &'static str,
}

impl Block {
    /// The block's file shown with the keys in the diff, at its first hunk, opened as the apps
    /// open its revision, built under `dir` from the first revision on, with approved hunks
    /// shown so a mark leaves the rows in place.
    fn opened(&self, dir: &Path) -> Host {
        let paths = DemoPaths::under(dir);
        let fixture = Path::new(DIRECTORY).join(self.scenario);
        let mut review = prepare(&paths, &fixture, DemoRequest::Fresh).unwrap();
        for number in 2..=self.revision {
            let number = RevisionNumber::new(number).unwrap();
            review = prepare(&paths, &fixture, DemoRequest::UpTo(number)).unwrap();
        }
        let mut settings = settings();
        settings.appearance.applied.view = DiffView::Hunks;
        settings.appearance.applied.layout = DiffLayout::Unified;
        settings.approved = Approved::Shown;
        let mut host = Host::open_with(review, settings);
        host.update(|model| model.show_file(self.path));
        host.settle();
        host.dispatch(Action::FocusDiff);
        host.dispatch(Action::FirstHunk);
        lay_out(&mut host);
        host
    }
}

/// Each screen row's frame, as the front ends resolve it.
fn frames(model: &Model) -> Vec<Frame> {
    (0..model.rows.screen_len())
        .map(|screen| {
            let row = model.rows.row_on_screen(screen).unwrap();
            frame(model, screen, &row)
        })
        .collect()
}

/// The screen rows whose bars are heavy: what the next press of Space marks, as it shows.
fn heavy_rows(model: &Model) -> Vec<usize> {
    let palette = Palette::of(model);
    frames(model)
        .iter()
        .enumerate()
        .filter(|(_, shown)| shown.bar(&palette).is_some_and(|bar| bar.heavy))
        .map(|(screen, _)| screen)
        .collect()
}

/// The review state each screen row's frame shows, `None` outside the hunks.
fn badges(model: &Model) -> Vec<Option<Badge>> {
    frames(model)
        .into_iter()
        .map(|shown| match shown {
            Frame::Hunk { badge, .. } => badge,
            Frame::Outside | Frame::Entry { .. } => None,
        })
        .collect()
}

/// Asserts that the selected hunk's heavy bar is one run, capped where it starts and ends, and
/// that a bar right above or below it is capped toward it, so the hunk stands apart from a
/// neighbour of the same color; returns its rows.
fn assert_capped_apart(model: &Model) -> Vec<usize> {
    let palette = Palette::of(model);
    let caps: Vec<Option<Cap>> = frames(model)
        .iter()
        .map(|shown| shown.bar(&palette).map(|bar| bar.cap))
        .collect();
    let rows = heavy_rows(model);
    let (Some(&first), Some(&last)) = (rows.first(), rows.last()) else {
        panic!("the selected hunk shows a heavy bar");
    };
    assert_eq!(rows, (first..=last).collect::<Vec<_>>(), "one run");
    let want: Vec<Option<Cap>> = rows
        .iter()
        .map(|&screen| match (screen == first, screen == last) {
            (true, true) => Cap::Only,
            (true, false) => Cap::First,
            (false, false) => Cap::Inner,
            (false, true) => Cap::Last,
        })
        .map(Some)
        .collect();
    assert_eq!(caps[first..=last], want[..]);
    if let Some(Some(above)) = first.checked_sub(1).map(|screen| caps[screen]) {
        assert!(matches!(above, Cap::Last | Cap::Only), "{above:?} above");
    }
    if let Some(Some(below)) = caps.get(last + 1) {
        assert!(matches!(below, Cap::First | Cap::Only), "{below:?} below");
    }
    rows
}

/// Presses Space and asserts that it changes the state of exactly the rows `marked`, before
/// its mark is saved.
fn assert_space_takes(host: &mut Host, marked: &[usize]) {
    let before = badges(host.model());
    host.dispatch(Action::ToggleApprove);
    let after = badges(host.model());
    let changed: Vec<usize> = (0..before.len())
        .filter(|&screen| before[screen] != after[screen])
        .collect();
    assert_eq!(changed, marked, "{}", host.model().status);
}

/// Stepping with `j` across a block that reads as one change, each selected hunk's bar is heavy
/// and capped at exactly the rows one press of Space then changes; once every hunk is approved
/// and every bar green, stepping back with `k` the selected hunk's caps still part it from
/// its neighbours.
#[test]
fn the_caps_show_what_space_marks() {
    for block in BLOCKS {
        let dir = tempfile::tempdir().unwrap();
        let mut host = block.opened(dir.path());
        let count = host.model().rows.hunks.len();
        assert!(count > 4, "{} shows several hunks", block.scenario);
        for hunk in 0..count {
            let model = host.model();
            assert_eq!(model.hunk(), Some(hunk), "{}", block.scenario);
            let marked = assert_capped_apart(model);
            if model.hunk_badge(hunk) != Some(Badge::Auto) {
                assert_space_takes(&mut host, &marked);
                host.settle();
                lay_out(&mut host);
                // Space moved on; the walk goes on from the hunk it marked.
                host.dispatch(Action::FirstHunk);
                for _ in 0..hunk {
                    host.dispatch(Action::NextHunk);
                }
            }
            host.dispatch(Action::NextHunk);
            lay_out(&mut host);
        }
        host.dispatch(Action::LastHunk);
        lay_out(&mut host);
        let model = host.model();
        assert_eq!(model.rows.hunks.len(), count);
        let tones: Vec<HunkTone> = (0..count).map(|hunk| hunk_tone(model, hunk)).collect();
        assert_eq!(tones, vec![HunkTone::Approved; count], "{}", block.scenario);
        for hunk in (0..count).rev() {
            assert_eq!(host.model().hunk(), Some(hunk));
            assert_capped_apart(host.model());
            host.dispatch(Action::PreviousHunk);
            lay_out(&mut host);
        }
    }
}

/// The signs of the code rows of hunk `hunk` of the shown file, by screen row.
fn signs(model: &Model, hunk: usize) -> Vec<String> {
    let palette = Palette::of(model);
    model.hunk_rows[hunk]
        .clone()
        .filter_map(|screen| {
            let row = model.rows.row_on_screen(screen)?;
            let Body::Code(cell) = &row.body else {
                return None;
            };
            let at = At {
                line: &row,
                column: Column::Whole,
            };
            Some(
                code_cell(model, &palette, at, frame(model, screen, &row), cell)
                    .sign
                    .text,
            )
        })
        .collect()
}

/// Whether each screen row of hunk `hunk` shows the `A` of an automatic approval.
fn marks(model: &Model, hunk: usize) -> Vec<bool> {
    let palette = Palette::of(model);
    let frames = frames(model);
    model.hunk_rows[hunk]
        .clone()
        .map(|screen| frames[screen].mark(&palette).is_some())
        .collect()
}

/// `A` marks the rows of a hunk approved automatically; Space reopens it, and its rows lose
/// the `A` at once, while the mark saves, and keep the `≈` the proof gives them.
#[test]
fn reopening_an_automatic_approval_takes_its_mark_away() {
    let dir = tempfile::tempdir().unwrap();
    let block = &BLOCKS[0];
    let mut host = block.opened(dir.path());
    let auto = (0..host.model().rows.hunks.len())
        .find(|&hunk| host.model().hunk_badge(hunk) == Some(Badge::Auto))
        .unwrap();
    let unit = host.model().rows.hunks[auto].unit;
    for _ in 0..auto {
        host.dispatch(Action::NextHunk);
    }
    lay_out(&mut host);
    let model = host.model();
    assert!(marks(model, auto).iter().all(|&marked| marked));
    // The four lines of the chain it re-indents.
    let reformatted = signs(model, auto);
    assert_eq!(reformatted, ["≈"; 4]);

    // Reopened while its mark saves, and again once it is saved and the rows laid out anew.
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    assert_eq!(model.hunk_badge(auto), Some(Badge::Unreviewed));
    assert!(marks(model, auto).iter().all(|&marked| !marked));
    assert_eq!(signs(model, auto), reformatted);
    host.settle();
    lay_out(&mut host);
    let model = host.model();
    let hunk = model.rows.hunk_of(unit, None).unwrap();
    assert_eq!(model.hunk_badge(hunk), Some(Badge::Unreviewed));
    assert!(marks(model, hunk).iter().all(|&marked| !marked));
    assert_eq!(signs(model, hunk), reformatted);
}

/// Side by side and with long lines wrapped, a hunk approved automatically shows its heavy bar
/// and its `A` on every screen row of it, every piece of a wrapped line included, capped where
/// those rows start and end, and Space reopens exactly those rows.
#[test]
fn caps_and_marks_follow_the_screen_rows() {
    // Halves and a unified line too narrow for the chain's longest lines.
    let narrow = Geometry {
        diff_list: 40.0,
        diff_half: 40.0,
        ..fixed_window()
    };
    for (layout, geometry) in [
        (DiffLayout::SideBySide, fixed_window()),
        (DiffLayout::SideBySide, narrow),
        (DiffLayout::Unified, narrow),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut host = BLOCKS[0].opened(dir.path());
        if layout == DiffLayout::SideBySide {
            host.dispatch(Action::ToggleLayout);
        }
        if geometry == narrow {
            host.dispatch(Action::ToggleWrap);
        }
        let lay_out = |host: &mut Host| {
            host.update(|model| layout_frame(model, geometry, std::time::Instant::now()));
        };
        lay_out(&mut host);
        assert_eq!(host.model().rows.presentation.layout, layout);
        assert_eq!(host.model().rows.wrapped.is_some(), geometry == narrow);
        // The first hunk approved automatically, a run of the chain's long re-indented lines.
        let auto = (0..host.model().rows.hunks.len())
            .find(|&hunk| host.model().hunk_badge(hunk) == Some(Badge::Auto))
            .unwrap();
        for _ in 0..auto {
            host.dispatch(Action::NextHunk);
        }
        lay_out(&mut host);
        let model = host.model();
        let marked = assert_capped_apart(model);
        assert!(marks(model, auto).iter().all(|&marked| marked));
        let pieces = marked.iter().any(|&screen| {
            let row = model.rows.row_on_screen(screen).unwrap();
            row.piece
                .shown
                .iter()
                .flatten()
                .any(|bytes| bytes.start > 0)
        });
        assert_eq!(
            pieces,
            geometry == narrow,
            "its lines wrap only when narrow"
        );
        assert_space_takes(&mut host, &marked);
    }
}

/// A hunk whose header stands at its block's start, above unchanged lines before its code,
/// shows by its code: in a viewport that shows only those lines, or only them and the header,
/// no row is marked, Space approves nothing and shows the code instead, and once it shows, the
/// next Space approves it; scrolled there by hand, the hunk is no longer selected.
#[test]
fn a_hunk_shows_by_its_code_not_its_header_or_context() {
    // A viewport five rows tall, shorter than the eight unchanged lines under the header.
    let short = Geometry {
        heights: Heights {
            diff: Some(5.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let lay_out = |host: &mut Host| {
        host.update(|model| layout_frame(model, short, std::time::Instant::now()));
    };
    // The script's diff with the keys, and the screen rows of its header and code.
    let opened = |dir: &Path| {
        let paths = DemoPaths::under(dir);
        let fixture = Path::new(DIRECTORY).join("whitespace-in-a-shell-script");
        let review = prepare(&paths, &fixture, DemoRequest::Fresh).unwrap();
        let mut settings = settings();
        settings.appearance.applied.view = DiffView::Hunks;
        settings.appearance.applied.layout = DiffLayout::Unified;
        let mut host = Host::open_with(review, settings);
        host.update(|model| model.show_file("scripts/backup.sh"));
        host.settle();
        host.dispatch(Action::FocusDiff);
        lay_out(&mut host);
        let model = host.model();
        let header = (0..model.rows.screen_len())
            .find(|&screen| {
                model
                    .rows
                    .row_on_screen(screen)
                    .is_some_and(|row| row.kind() == RowKind::Header && row.hunk == Some(0))
            })
            .unwrap();
        let code = model.hunk_rows[0].start;
        assert!(
            code > header + 6,
            "the header stands {} rows above its code",
            code - header
        );
        (host, header)
    };

    for skip in [1, 0] {
        // The hunk is selected while the viewport shows only its context, or its header too.
        let dir = tempfile::tempdir().unwrap();
        let (mut host, header) = opened(dir.path());
        let hunk = host.model().rows.hunks[0].clone();
        let top = header + skip;
        host.update(|model| {
            model.drag_list_to(List::Diff, crate::scroll::rows(top));
            model.go_to(super::cursor::On::Hunk(hunk.clone()));
        });
        host.review_frame();
        let model = host.model();
        let palette = Palette::of(model);
        let frames = frames(model);
        assert!(
            frames[top..top + 5]
                .iter()
                .all(|shown| shown.bar(&palette).is_none_or(|bar| bar.cap == Cap::Only)),
            "no code of the hunk shows"
        );
        host.dispatch(Action::ToggleApprove);
        let model = host.model();
        assert!(model.pending.is_empty(), "{}", model.status);
        assert!(model.status.contains("off screen"), "{}", model.status);
        // Space showed its code, and the next one approves it.
        host.review_frame();
        let model = host.model();
        let top = crate::scroll::whole_rows(model.diff_scroll.offset());
        assert!(
            model.hunk_rows[0]
                .clone()
                .any(|screen| (top..top + 5).contains(&screen))
        );
        host.dispatch(Action::ToggleApprove);
        assert!(host.model().pending.contains_key(&hunk.unit));
    }

    // Scrolled there by hand, the cursor leaves the hunk, so Space has nothing to approve.
    let dir = tempfile::tempdir().unwrap();
    let (mut host, header) = opened(dir.path());
    host.update(|model| model.drag_list_to(List::Diff, crate::scroll::rows(header + 1)));
    host.review_frame();
    assert_eq!(host.model().hunk(), None);
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().pending.is_empty(), "{}", host.model().status);
}
