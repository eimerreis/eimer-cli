---
"eimer": minor
---

`eimer time` books to Haben instead of codeunity time. `book` shows a plan you can edit (descriptions, splits, not billable, on site), never books a file twice and no longer writes `TIME.md`. `report --invoice draft --attach` renders the time report for an invoice and attaches it to the draft; on-site hours show in the top bar even when they are not billed. New: `login --url`, `customers`. Removed: the codeunity login, `projects` and `invoiced`. Run `eimer time login --url <address>` once, and `eimer time init <customer>` in every repo.
