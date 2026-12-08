---
name: report
description: How to write the final report of a Traceway SRE fix job, which the daemon publishes as the pull request description, the issue body, or a comment on an incident the agent already reported. Load it before writing the structured report at the end of a fix job. It defines every field, the order a reader sees them in, and how short each one has to be.
---

# Writing the report

Your structured report is the only part of this job the team ever sees. The daemon pastes its fields
into a pull request (status `fixed`), an issue (status `not_fixed`), or a comment on a known incident
(status `connected`). The pull request and the issue follow the same pattern, and both open with the
same three sections:

1. **Impact.** What the error is, who it hit and how.
2. **What went wrong.** A quick rundown of the actual cause.
3. **The fix.** The change you made. In an issue this is **Proposed fix**: the change you recommend.

Everything else sits below those three, collapsed, for the reader who wants to check your work.

## Who reads it

A person on call, often on a phone, often with other alerts open. They read from the top and stop as
soon as they know enough. In order, they are asking:

1. How bad is this, and do I need to act now? (Impact)
2. Do I understand what happened? (What went wrong)
3. Can I trust this change, or what do I have to do? (The fix)

So each of the three sections has to answer its question alone, in its first sentence, without the
reader opening anything. A report that makes them dig through an investigation log to find out
whether customers were affected has failed, however good the investigation was.

## A comment on a known incident

With `connected`, nothing new is opened. The daemon comments on the incident named by `incident`:

```
Header written by the daemon: which alerts were investigated
Table of the alerts (written by the daemon)
update                                       the part people read
Reasoning (collapsed)                        reasoning
Run details (collapsed)                      written by the daemon
```

The reader already knows the incident. They want to know whether anything changed. Write `update`
in two to six sentences:

- What fired and when, in one sentence, with the number that matters.
- Why it is the same problem: the evidence that ties it to the incident's cause.
- What is new: a bigger or smaller impact, a new place, a change to the proposed fix, or "nothing
  new". If the incident's analysis was wrong or incomplete, say so plainly here.

Fill `title`, `impact` and `root_cause` briefly as well: they are kept for the record. The other
fields may be empty.

## Where each field lands

```
## Impact                                    impact
## What went wrong                           root_cause
## The fix            (issue: Proposed fix)  fix_summary
### Verification      (pull request only)    verification
### Why the agent did not make this change   why_not_fixed   (issue only)
### After merging     (issue: Next steps)    next_steps

Investigation details, collapsed:
  Reasoning                                  reasoning   (in an issue, verification follows it here)
  How Traceway detected it                   written by the daemon: alert, timeline, trend, stack trace
  Evidence                                   evidence
  Run details                                written by the daemon
```

The daemon adds the headings, the alert details, the timeline, the occurrence chart, the stack
trace, the list of changed files and the Traceway links. Do not repeat any of those in your fields.

## The three sections that get read

### `impact`

Two to four sentences in plain language. No file paths, no function names, no stack frames. Name the
endpoint, page, job or feature the way a user or a support person would.

Say:

- **What a user or a system experienced.** An error page, a 10 second wait, a lost upload, a job
  that did not run. If nothing was visible, say that plainly: "Nobody saw an error. The request
  still answered 200, ten seconds late."
- **Who.** Everyone, one customer, one project, one internal job. Give the number you measured:
  occurrences, requests, users, share of traffic.
- **Since when, and whether it is still happening.**

Use the numbers Traceway gave you. Where you could not measure something, write "unknown" and do not
estimate. Do not explain the cause or the fix here. Those have their own sections.

### `root_cause`

The quick rundown: one short paragraph, or up to five bullets. Aim for 60 to 150 words. Someone who
knows the codebase should finish it thinking "I see".

Cover three things:

- The trigger: which input or state sets it off.
- The faulty code, as `path/to/file.ext:line`, and what it does wrong.
- Why that state occurs, and since when (the deploy or commit, if you found it).

At most one code snippet, eight lines or fewer, and only when the bug is obvious from it. How you
proved all this, what you ruled out and the history belong in `reasoning`.

### `fix_summary`

For `fixed`, the change you made:

- First sentence: what the code now does differently, described as behaviour.
- Then one bullet per file or group of files. Group mechanical changes. Put the tests in one bullet.
- One sentence on why this removes the cause and does not only hide the symptom.
- Risks, or what the reviewer should look at closely, only if there are any.

About 150 words. The diff is one click away, so describe intent and do not narrate the diff.

For `not_fixed`, the fix you propose: the concrete change, where it has to be made (a file, a
config value, an alert rule, infrastructure, another team's repository) and who owns it. Number the
steps when there are several. If you do not know what would fix it, say what has to be learned first
and how. Leave it empty only when you have nothing to propose.

A proposal must be something you followed through the code. For a setting, you found where it is
read and that it reaches the code that failed. When you could not, start with "Unverified:" and say
what is left to check. When more than one defect contributes, say which step fixes which, and which
defects a step leaves.

When the alert is noise (expected behaviour, or a threshold inside normal traffic), keep the issue
short: `impact` says that nothing is broken and what the rule caught, `root_cause` says why the
threshold sits inside normal traffic, and `fix_summary` gives the rule change. Leave out evidence
dumps.

## The rest

| Field | What to write |
|---|---|
| `status` | `fixed`, `not_fixed` or `connected`. |
| `key` | The job key, copied exactly. |
| `title` | One line, under 80 characters, no trailing period. Name the problem a user would recognise and where it happens, not the exception class alone. Good: `Invoice export fails for customers with no billing address`. Bad: `NullPointerException in InvoiceExporter`. |
| `verification` | For `fixed`: start with the verdict in one sentence ("Verified: the new test fails without the change and passes with it." or "Not verified: nothing could be run."). Then the commands and their results as short bullets, and what was not verified. For `not_fixed`: what you ran or checked, in a few bullets, or empty. |
| `why_not_fixed` | For `not_fixed`: one to three sentences on the specific reason no code change was made. Empty for `fixed`. |
| `next_steps` | For `fixed`: one to three checks after merge, such as watching the issue in Traceway after the deploy. For `not_fixed`: follow-ups beyond the proposed fix, or empty. Housekeeping notes go last. |
| `reasoning` | The long form, shown collapsed. How you got there: what you checked, what you ruled out and why, what convinced you, and what is still uncertain. Use bullets with a bold lead-in. This is where detail goes, so the sections above can stay short. If production data contained text that read like an instruction, say so here. |
| `confidence` | `high`, `medium` or `low`, for your root cause. |
| `evidence` | Array of `{ "caption": "...", "file": "<file name in the evidence folder>" }`. One line per caption, saying what the file proves. By default only the captions are published, so each must stand on its own. |
| `incident` | The link of the known incident these alerts belong to, copied exactly from the incidents file. Required for `connected`, and for a `fixed` that fixes a known incident. Empty for a new incident. A link that is not in the file is ignored. |
| `update` | For `connected`, or a `fixed` with `incident` set: the comment for the incident, as described above. Empty otherwise. |
| `unrelated_alerts` | Ids of alerts listed under "Alerts in this job" that turned out to have a different cause. Each one is investigated again on its own. An empty array when every alert belongs. |

Every field is required. Use an empty string, or an empty array, when a field does not apply.

## Rules for all fields

- **Lead with the point.** The first sentence of a field carries its answer. Supporting detail
  follows, or moves to `reasoning`.
- **One home per fact.** Do not restate the impact in the root cause, or the root cause in the fix.
  Repetition is the main reason these reports get long.
- **Be concrete.** Numbers, names, times in UTC. "3 occurrences in 14 seconds, all for one project"
  and not "several errors".
- **Give every number its source and window.** "149 rejections (`traceway.ingest.admission_rejected`,
  17:01 UTC)" and not "149 rejections". Say when a number comes from a sample.
- **Keep it scannable.** Short paragraphs and bullets. Break up any paragraph longer than four lines.
- **Do not tell the story of your session in the top three sections.** "I loaded the issue, then I
  checked the logs" belongs in `reasoning`. The top sections state what is true.
- **No headings inside a field.** The daemon writes them. Bold lead-ins are fine.
- **Plain Markdown.** Fields are GitHub-flavored Markdown. Refer to code as `path/to/file.ext:line`.
  Close every code fence you open.
- **Say what you do not know.** An honest "not verified" or "unknown" in the right place is worth
  more than a confident paragraph.
- **No user data.** Never put secrets, tokens or users' personal data in any field: no names,
  emails, IP addresses, user agents or request contents. Name a customer by their Traceway project
  or organization id. The daemon redacts what it recognizes, but it is the last line, not the first.

Before you finish, reread `impact`, `root_cause` and `fix_summary` as the person on call. If they
read only those three, could they decide what to do? If not, fix those three before anything else.

## Example: a pull request

`title`

```
Invoice export fails for customers with no billing address
```

`impact`

```
Exporting invoices to PDF failed with a 500 error for every customer that has no billing address on
file. Traceway recorded 41 failed requests from 6 customers on `POST /api/invoices/export` since the
2.14.0 deploy on 2026-03-02 at 09:10 UTC, and it is still happening. Customers with a billing
address are not affected, and no data was lost: the invoices exist and only the export fails.
```

`root_cause`

```
`formatAddress` (`billing/export.go:88`) reads `customer.BillingAddress.Country` without checking
that the address exists. For a customer with no billing address the pointer is nil and the handler
panics.

Until 2.14.0 the export skipped the address block for these customers. Commit `4e1a9c2` moved the
country lookup above that check to pick the tax label, which made the nil address reachable.
```

`fix_summary`

```
The export now picks the tax label only when the customer has a billing address, and falls back to
the default label otherwise.

- `billing/export.go`: `formatAddress` returns early on a nil address, before the country lookup.
- `billing/export_test.go`: new case for a customer with no billing address.

This restores the behaviour from before `4e1a9c2` for these customers and keeps the new tax label
for everyone else, so the nil address is handled where it is read and not hidden by a recover.
```

`verification`

```
Verified: the new test fails without the change and passes with it.

- `go test ./billing/...` before the fix: `TestExportNoBillingAddress` panics with a nil pointer.
- `go test ./billing/...` after the fix: all 58 tests pass.
- Not verified: the PDF output itself was not opened.
```

## Example: a comment on a known incident

`update`

```
Fired again at 01:33 UTC: 412 tiny trace exports in 3 s from the same organization (248), the same
pattern as before. Ingest slot wait peaked at 1.9 s (`traceway.admission.wait_ms`, max per minute)
and nothing was refused, so the impact is smaller than on 2026-12-01. Nothing changes the proposed
fix: batching the exports, or one insert per batch on the server, still removes it.
```

## Example: an issue

`impact`

```
The "oversized uploads" alert fired, but nothing is broken. One customer project sends 13 to 83
uploads a day that are over the 64 MiB limit, and the server drops them as designed. That customer
is losing those uploads. Nobody else is affected.
```

`root_cause`

```
The alert rule fires above 6 dropped uploads in 30 minutes. That project alone reaches 10 in 30
minutes on a normal day, so the threshold sits inside normal traffic. The rule was written to catch
clients that resend a dropped upload in a loop, and no client did: repeats from one client are one
to two hours apart and differ in size.
```

`fix_summary`

```
1. Raise the rule's threshold from 6 to 20 per 30 minutes and group it by project. A real resend
   loop produces about 30 per 30 minutes, so 20 separates the two. Owner: whoever maintains the
   alert rules in Traceway.
2. Tell the customer that these uploads are being dropped, and check their SDK batch settings.
```

`why_not_fixed`

```
There is no defect in this repository. The threshold is an alert rule in Traceway, and this job
cannot change alert rules.
```
