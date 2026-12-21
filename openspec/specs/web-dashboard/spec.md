# web-dashboard Specification

## Purpose

Operator views over live work — extended so lease-mode decisions are readable: why each request waits, which slot holds what, and what the scheduler lost.

## Where it lives

`src/web/overview.rs` payloads, `src/web/app.js` / `app.css` front-end —
the Overview Capacity and Activity panels, the Logs table and the Reviews
page.

## Requirements

### Requirement: The dashboard is off until a credential exists

The web UI SHALL be disabled unless a password or `password_hash` is configured (file or `LLMHERD_UI_PASSWORD`); sign-in at `/ui/login` sets an in-memory session cookie, HTTP basic with the same credentials is accepted by scripts under `/ui/api/*`, and more than 10 failed sign-ins within 10 minutes SHALL answer `429` until the window passes. A `password_hash` wins over any plaintext password.

#### Scenario: Anonymous API is refused, login page answers

- **WHEN** a dashboard password is configured and an anonymous client hits `/ui/api/*` and then `/ui/login`
- **THEN** the API answers `401` and the login page answers `200`

#### Scenario: Password brute force slows down

- **WHEN** more than ten sign-in attempts fail within ten minutes
- **THEN** further attempts get `429` until the window passes

### Requirement: Settings page edits appconf.yaml live

The Settings page SHALL rewrite `appconf.yaml` on save (previous version kept as `.bak`, undo restores it), show each value's source with command-line/env values locked and a default-removal action, keep startup-only settings visibly restart-pending, and changing the admin password SHALL store an argon2id hash that wins over plaintext and signs other sessions out.

#### Scenario: Live keys take effect without restart

- **WHEN** metrics token or timeout limits are changed in Settings
- **THEN** they apply immediately while restart-only settings report pending

### Requirement: Backends page edits the backend list

The Models page (the Backends page renamed; route `#models`, `#backends` maps to it) SHALL organize its content in tabs Backends, Models and Aliases, remembering the last tab per browser. It SHALL add backends by probing them first, disable a backend so new requests stop at once, remove as disable-plus-drop-at-restart, carry names and the per-backend log-capture switch into the saved file, and render read-only when backends came from `--backend-urls`.

#### Scenario: Disable stops new work

- **WHEN** a backend is disabled from the page
- **THEN** no new request is routed to it while in-flight requests complete

#### Scenario: The old route opens the page

- **WHEN** a bookmarked `#backends` address is opened
- **THEN** the Models page opens on its Backends tab

### Requirement: Model filtering rules serve or hide

Model policy SHALL be case-insensitive glob rules (per-all or per-backend) where hide rules always win, an allow mode honors only allow rules while rules of the other kind are kept across mode switches, a hidden model is left out of the merged listings and a request naming it gets an immediate `404 model not found`, and exact-name toggles from a backend's model list add or remove a single rule scoped to that backend.

#### Scenario: Hidden model cannot be reached by alias spelling

- **WHEN** `llama3:latest` is hidden and a request asks for `llama3`
- **THEN** routing-matched visibility applies and the request is refused

#### Scenario: A switched-off model hides only its backend

- **WHEN** a model served by two backends is switched off in one backend's list
- **THEN** the other backend still serves it, and switching it back on removes only that scoped rule

### Requirement: The Logs window is time-bounded and journaled

The Logs list SHALL return the whole requested time window (no row-count limit), answer unmodified windows with `etag`/`304`, keep live rows over a journal that restores history after a restart (journalled rows only offer logs their files can still open), and keep log sequence numbers stable across in-memory eviction.

#### Scenario: Restart does not blank the panel

- **WHEN** the proxy restarts and the Logs page opens
- **THEN** retained journal history is listed and restorable rows still open their conversations

### Requirement: The Usage page totals tokens by grouping, filters and period

The dashboard SHALL have a Usage page that totals tokens grouped by tenant,
tenant + key label, model, backend or day. Its time interval — a rolling
window, a calendar period or a custom from/to interval — and its tenant,
model and backend scope come from the shared Filters; the page keeps only
Group by and Split by plus a chip naming the live scope. The endpoint
keeps its period names and SHALL also answer an explicit millisecond
range and comma-separated multi-value filters.

#### Scenario: Combined query sums what it shows

- **WHEN** the operator groups by model, selects two backends and a custom
  interval in the shared Filters, and opens Usage
- **THEN** the summary, chart and table show the per-model totals for that
  scope, and the table's rows sum to the summary

#### Scenario: Quiet period shows zeros

- **WHEN** nothing was served in the selected interval
- **THEN** the page renders a zeroed summary and empty tables, not an error

#### Scenario: The page names the identity client

- **WHEN** the operator opens the Usage page
- **THEN** its grouping controls, its scope chip and its table header say
  tenant, and no control on the page says user

### Requirement: Dashboard shows the all-time token total

The dashboard top bar SHALL show the all-time token total as one figure,
refreshed with the normal dashboard poll, and it SHALL equal the Usage
page totals when the shared Filters carry the calendar period All time
(the Usage "All time" summary answers under that same choice).

#### Scenario: The total answers from any page

- **WHEN** any dashboard page is open
- **THEN** the top bar shows the all-time token figure, and it matches the
  Usage page with All time chosen in Filters

### Requirement: The Usage page splits a grouping by day

The Usage page SHALL offer a day split for the tenant, tenant + label, model and backend groupings. `GET /ui/api/usage` SHALL answer a `by=day` query with one row per entity per local calendar day and a separate list of per-day totals. The page SHALL show the period in one chart — one bar per entity per day, the five largest entities plus a `rest` bar — and one table whose figures sum to the summary, drawing at most its newest 31 days. An unknown `by` value SHALL answer `400`.

#### Scenario: Tokens per client per day

- **WHEN** the operator groups by tenant and turns the day split on
- **THEN** one chart shows a group of bars per day — one bar per tenant, the five largest of the period plus a `rest` bar — and the table lists one row per tenant per day (tenant, day, in, cached, out, total, requests)

#### Scenario: A long range draws the newest days

- **WHEN** the split is on for a period longer than 31 days
- **THEN** the chart draws its newest 31 days and its title names that window, while the table still lists every day of the period

#### Scenario: A split under a filter

- **WHEN** the operator filters one model and turns the day split on
- **THEN** the chart and the table hold that model's per-day figures only, and they still sum to the summary

#### Scenario: The day grouping offers no split

- **WHEN** the grouping is day
- **THEN** the page shows no day-split control, because a day split of day adds nothing

#### Scenario: A phone draws the split as rows

- **WHEN** the page is narrower than its phone breakpoint with the split on
- **THEN** the chart draws one row per day with its bars horizontal and that day's total beside the row, holding the same figures as the desktop columns

#### Scenario: The split survives a reload

- **WHEN** the operator turns the split on, reloads the page, and returns to Usage
- **THEN** the grouping and the split come back as they were left

### Requirement: A day split keeps its answer bounded

The day split SHALL return at most 500 entity-day rows, biggest first, and the table SHALL say in one line when rows were left out. The summary and the per-day totals SHALL count every token in the period whatever the returned row list holds.

#### Scenario: A long split range lists the biggest pairs

- **WHEN** a period holds more than 500 entity-day rows
- **THEN** the table lists the 500 largest and one line says the rest is left out of the list only

#### Scenario: A bounded list still sums on the chart

- **WHEN** the returned row list is truncated
- **THEN** the per-day totals add up to the summary total

### Requirement: The Overview marks a conversation's priority beside its name

The Overview SHALL show a conversation's priority mark before its name — after the tenant swatch in a Requests lane label, and immediately before the session name in a Now conversation header — so a long name clips on the right instead of pushing the mark out of the column. A mark that is a control keeps its click action where it moves. A request that belongs to no session carries no mark.

#### Scenario: A long name keeps its mark

- **WHEN** a lane's tenant or session name is too long for the label column
- **THEN** the mark still shows at the left of the name and the name is the thing clipped at the right edge

#### Scenario: The header mark still cycles

- **WHEN** the operator clicks the mark in a conversation header
- **THEN** the level advances normal -> high -> top -> low as before, and the mark shown is the new level

#### Scenario: A session-less request carries nothing

- **WHEN** a row on the Overview belongs to no session
- **THEN** its name shows no priority mark

### Requirement: Priority levels read without colour

Each priority level SHALL carry its own shape as well as its own colour: `low` a chevron pointing down, `normal` a flat bar, `high` one chevron pointing up, `top` two stacked chevrons. The mark SHALL be drawn rather than taken from a font, so no viewer's font is required, and it SHALL keep at least 3:1 against the panel it stands on in both themes. The Filters list SHALL show a level the same shape the Overview shows for it.

#### Scenario: Four levels, four shapes

- **WHEN** the Overview shows conversations at all four levels side by side
- **THEN** each level's mark is a different shape, and the level is told without reading its colour

#### Scenario: The default level is visible

- **WHEN** a session has no priority yet and the page is open in either theme
- **THEN** its mark is drawn in the muted token and stays legible against the panel, in the lane and in the header alike

#### Scenario: The filter list agrees with the board

- **WHEN** the operator opens Filters and looks at the priority list
- **THEN** each level there carries the same shape the Overview draws for it

### Requirement: Shared components render as Primer Product UI

The dashboard's shared components — buttons, form controls, panels, tables, status labels, counters, toasts and dialogs — SHALL render with Primer Product UI styles. The neutral surface, text and border colours and the light and dark themes SHALL come from Primer colour tokens, with the dark theme following the system automatically. App-specific hues that carry queue meaning (stage colours, tenant identity swatches, priority colours) are exempt and keep their own tokens beside the Primer ones.

#### Scenario: The dark theme follows the system

- **WHEN** the operating system switches between light and dark
- **THEN** the dashboard follows without a reload or a stored choice

#### Scenario: The look is self-hosted

- **WHEN** the dashboard is opened with no internet access
- **THEN** it renders complete — no component or style is fetched from outside the proxy

#### Scenario: Priority still reads without colour

- **WHEN** a priority mark is shown
- **THEN** it carries its icon and word, not colour alone

### Requirement: Interface icons are Octicons

Every interface icon — navigation, buttons, disclosure and fold controls, status dots, error marks and priority stars — SHALL be an inline Octicon SVG, not a text glyph. Icons SHALL come from the vendored icon set at 16 px and take the current text colour.

#### Scenario: No glyph fallback boxes

- **WHEN** the dashboard renders on a system with a sparse icon font
- **THEN** every icon still draws, because each one is inline SVG

#### Scenario: Control icons match their label

- **WHEN** a button shows an icon and text (Filters, Reload config, fold and unfold)
- **THEN** the icon is the Octicon for that action and sits inline with the text

### Requirement: The brand mark is the llmherd illustration

The favicon, the home-screen icon and the sidebar brand SHALL show the llmherd illustration (the sheep-and-corgi mark from `docs/llmherd.png`) with its background removed, shipped inside the binary like every other asset. (added mid-stage)

#### Scenario: The tab and the sidebar show the herd

- **WHEN** the dashboard is opened in a browser
- **THEN** the tab icon and the sidebar brand draw the illustration, not a text glyph

### Requirement: Primer and Octicons ship with the binary

The compiled Primer stylesheet with its colour tokens, and the Octicon path data for the icons in use, SHALL be vendored in the repository at a pinned upstream version and served by the proxy itself as static assets. A committed script SHALL regenerate them from the pinned packages.

#### Scenario: A fresh checkout renders without a build

- **WHEN** the proxy is built from a fresh clone with no npm install
- **THEN** the dashboard renders with Primer styles and Octicons from the checked-in files

#### Scenario: The vendored versions are recorded

- **WHEN** someone asks which Primer and Octicons versions ship
- **THEN** the regen script names the pinned package versions

### Requirement: Vendored icons hold all their paths

Added mid-stage, found on the operator's check. The vendored icon bundle SHALL carry every path of a multi-path octicon, so no glyph renders a fragment (the copy-key button once showed a bare corner).

#### Scenario: The copy icon is whole

- **WHEN** the dashboard draws the copy-key button on a key row
- **THEN** the icon shows the full two-sheet copy glyph, as do the other multi-path icons in the bundle

### Requirement: The side rail collapses to an icon column

On viewports wider than the phone breakpoint the side rail SHALL offer a
collapse toggle. Collapsed, the rail SHALL show the section links as
centred icons only (still routing to their pages, each carrying the
section name as tooltip and accessible name) and SHALL stay collapsed
across reloads.
Expanded is the default. The phone drawer SHALL keep its current
behaviour.

#### Scenario: Collapse keeps navigation usable

- **WHEN** the operator collapses the rail and clicks the package icon
- **THEN** the app shows the Models page and the icon still marks the
  active section

#### Scenario: The collapsed choice survives a reload

- **WHEN** the operator collapses the rail and reloads the page
- **THEN** the rail comes back collapsed

#### Scenario: Tooltips name the collapsed icons

- **WHEN** the pointer rests on a collapsed nav icon
- **THEN** the section name shows, and the link's accessible name is
  that section name

### Requirement: The sign-in page shows the llmherd mark

The sign-in card SHALL show the llmherd logo image beside the word
**llmherd**, the same mark the sidebar brand uses, instead of the
**◆** text glyph. The mark file SHALL load without a session.

#### Scenario: Sign-in carries the mark

- **WHEN** the operator opens the sign-in page
- **THEN** the card head shows the llmherd logo image next to the
  product name

#### Scenario: The mark loads before sign-in

- **WHEN** an anonymous browser requests `/ui/logo.png`
- **THEN** it gets the image, not the login redirect

### Requirement: Settings page groups its settings into tabs

The Settings page SHALL present its settings as tabs (Limits, Routing, Security, Audit, Review, Logging) with one open at a time, sharing one draft and one save bar so edits from several tabs save together, and a `#settings/<tab>` link SHALL open the named tab.

#### Scenario: A draft spans tabs

- **WHEN** the operator edits one row in Limits, switches to Routing and saves
- **THEN** both changes are written in the one save and the tab switch lost neither

#### Scenario: A deep link opens a tab

- **WHEN** the operator follows a `#settings/review` link
- **THEN** the Settings page opens with the Review panel showing

### Requirement: Settings page offers every editable setting

Every setting the settings API accepts for editing SHALL have a control on the page: tenant priority and label autopin in Routing, Activity history hours and the history record cap in Logging, the audit watch floor, guard model and extra watch hosts in Audit, and the review per-message budget and review concurrency in Review. Every startup-only key SHALL carry a human label in the read-only block.

#### Scenario: A new knob saves into its section

- **WHEN** the operator sets the audit watch floor to `0.7` in the Audit tab and saves
- **THEN** `appconf.yaml` holds `settings.audit.watch_floor: 0.7` and no flat `audit_watch_floor` key

#### Scenario: Review limits are editable

- **WHEN** the operator sets the per-message budget and review concurrency in the Review tab and saves
- **THEN** `settings.review.max_message_chars` and `settings.review.concurrency` hold the new values

#### Scenario: Retention is editable

- **WHEN** the operator sets the Activity history hours to `48` and saves
- **THEN** `settings.history_hours` reads `48` and the Overview accepts a 48 h window

### Requirement: Config reload sits on the Settings page

The top bar SHALL carry no Reload config button. The Settings page SHALL offer **Reload config** in its save bar: it re-reads `appconf.yaml`, applies it, and redraws the form from the file's values.

#### Scenario: A hand edit is picked up from the page

- **WHEN** an operator edits `appconf.yaml` on the server and clicks **Reload config** on the Settings page
- **THEN** the form shows the file's new values and other live settings still apply without a restart

### Requirement: A backend's models carry the serve switch

The expanded model list of a backend SHALL show one model per row, in the
same second-level row style as a tenant's key rows, and every row SHALL
carry a serve/hide switch: off writes an exact-name hide rule scoped to that
backend, on removes it. A hidden row SHALL be dimmed with a struck name and
the switch off, and its Load or Unload action SHALL still work. The sidebar
SHALL have no Models item and the dashboard no Models page.

#### Scenario: Hide from the list where the model lives

- **WHEN** the operator switches a model off inside a backend's expanded list
- **THEN** the row dims with its struck name, `/v1/models` drops it on that backend, and no other backend changed

#### Scenario: A glob-hidden model shows through

- **WHEN** a glob hide rule hides a model on a backend and the operator switches that row on
- **THEN** the exact-name rule (if any) is removed but the glob keeps the model hidden and the row stays dimmed and struck

### Requirement: Model policy opens from the Backends page

The Backends page header SHALL carry a Model policy button opening a dialog
with the mode segment and the hide/allow rule editor (Add rule with backend
scope, Remove), behaving as the retired Models page did. A Counter on the
button SHALL count models hidden or partially hidden across backends and
show nothing at zero.

#### Scenario: Edit rules without leaving the backends

- **WHEN** the operator opens Model policy, adds a scoped hide rule and switches mode to "Serve only allowed"
- **THEN** the rule lists update in the dialog, the mode switch honors the same confirmation as before, and the backend chips re-render accordingly

#### Scenario: Nothing hidden

- **WHEN** every model every backend lists is served
- **THEN** the Model policy button shows no Counter

### Requirement: An old Models link opens the Backends page

A `#models` address SHALL open the Backends page, as the merged `#users`
link already does, so old bookmarks and pasted links land on the backends
instead of falling back to the Overview.

#### Scenario: A stale link lands on the backends

- **WHEN** the operator follows a `#models` link
- **THEN** the Backends page opens

### Requirement: Activity groups by backend or by user

The Activity box SHALL carry a grouping toggle with two choices: "By backend"
(the default, grouping rows under backend headers as before) and "By user"
(one header per display identity — the client, or `client:key` in key mode).
In both modes group headers sort alphabetically, the per-group session cap and
row content are identical, and the choice is remembered per browser.

#### Scenario: Switch to user groups

- **WHEN** the operator picks "By user" in the Activity box
- **THEN** rows regroup under one header per identity carrying its colour
  swatch, sorted alphabetically, and clicking a row still focuses its
  conversation in the list below

#### Scenario: The choice survives a reload

- **WHEN** the page reloads after "By user" was picked
- **THEN** Activity draws the user grouping again

#### Scenario: Key mode splits identities

- **WHEN** key mode is on and grouping is "By user"
- **THEN** each `client:key` identity forms its own group, as everywhere the
  identity is shown

### Requirement: Activity name column resizes

A drag handle between the name column and the track SHALL resize the Activity
name column: dragging widens or narrows it between 110 px and half the box,
the track takes the remaining width so the Activity box keeps its own width,
the width is remembered per browser, and double-clicking the handle restores
the default. On phones, where no name column is drawn, the handle is absent.

#### Scenario: A long name becomes readable

- **WHEN** the operator drags the handle to the right
- **THEN** the name column grows, the track shortens by the same amount, and
  more of each session name reads

#### Scenario: The width persists

- **WHEN** the page reloads after a drag
- **THEN** the name column keeps the width it was dragged to

#### Scenario: Double-click restores the default

- **WHEN** the operator double-clicks the handle
- **THEN** the column returns to its default width

### Requirement: Capacity shows session pills

Each online backend's capacity row SHALL list running sessions as squared
pills: priority mark left of the identity-coloured name. Waiting requests
draw the same pills dashed; each free slot gets its own muted pill; pills
hold one row per backend where they fit and wrap otherwise; each pill keeps
the tooltip its segment carried. A running or waiting pill SHALL click like
its Activity graph row: focus its conversation in the Details list,
unfolding and revealing it, and scroll it into view.

#### Scenario: Running sessions read as named pills

- **WHEN** two sessions run on a backend
- **THEN** the row shows one pill per session with its priority mark left of
  the name and its identity colour, clipped with an ellipsis when long, each
  tooltip naming tokens, state and elapsed time

#### Scenario: Waiting keeps its dashed shape

- **WHEN** a request waits for a backend with runs on it
- **THEN** it draws as a dashed-border pill on the row whose tooltip names
  its queue position and wait

#### Scenario: Each free slot gets its own pill

- **WHEN** a backend has free slots
- **THEN** the row carries one muted pill per free slot, so the free capacity
  reads as a row of empty pills

#### Scenario: Non-running states keep their text

- **WHEN** a backend is offline or loading a model
- **THEN** its row shows the text state instead of pills, and a waiting
  request any backend could take lists on the shared "any backend" row as
  dashed pills like the others

#### Scenario: A pill click focuses its conversation

- **WHEN** the operator clicks a running or waiting pill whose conversation
  is folded, or hidden behind the Show filter, in the Details list
- **THEN** the header unfolds, the Show filter flips to All when needed, and
  the header scrolls into view and flashes — as an Activity graph row does

### Requirement: The Tenants page carries a Blocked section

The dashboard SHALL show blocked IDs and blocked IP addresses as a Blocked section at the bottom of the Tenants page — one panel per list, each row keeping its Unblock action — with a count beside the section heading equal to the two lists' total. A disabled or blocked tenant SHALL need no list of its own: the Tenants row carries its badge and its Block or Unblock action. The sidebar SHALL have no Blocked item. An empty list SHALL keep its empty-state line.

#### Scenario: Blocked entries show under Tenants

- **WHEN** the operator opens the Tenants page while an id and an IP are blocked
- **THEN** the Blocked section lists both, under heads **Blocked IDs** and **Blocked IP addresses**, with working Unblock actions, and the heading's count is the two lists' total

#### Scenario: A disabled tenant needs no second list

- **WHEN** a registered tenant is disabled
- **THEN** it shows in the tenant list with its badge and its Unblock action, and the Blocked section holds no tenant rows

#### Scenario: Nothing is blocked

- **WHEN** no id or IP is blocked
- **THEN** both panels show their empty-state lines and the heading shows no count

### Requirement: The Tenants page carries a Tenants settings section

The Tenants page SHALL end with a Settings section holding the **Label autopin** toggle and a short standing explanation of what it does — not in the page toolbar and not only in a tooltip. The row SHALL be shaped like a row of the Settings screen: name with its help text beside the control.

#### Scenario: Autopin has its place and its words

- **WHEN** the operator opens the Tenants page
- **THEN** below the Blocked section a Settings head sits over a panel whose row carries the Label autopin **toggle** and two sentences on what enrolling a `tenant:label` key means

### Requirement: An old Blocked link opens the Tenants page

A `#blocked` address SHALL open the Tenants page, as the merged `#users` link already does, so old bookmarks and pasted links land on the section instead of falling back to the Overview. A `#clients` address from before the tenant rename SHALL open the Tenants page too.

#### Scenario: A stale link lands on the section

- **WHEN** the operator follows a `#blocked` or `#clients` link
- **THEN** the Tenants page opens with the Blocked section below the tenant list

### Requirement: Filters carries a custom date-time interval

The Filters dialog's Time section SHALL offer a Custom interval picked with
a start and an end date-time input. Both ends are required and the start
must precede the end; Apply refuses anything else. The interval applies
wherever the shared filters apply: Overview draws at most its last 24 h,
Logs hides rows after the end, Usage totals its full span, and Reviews
keeps only reviews whose time falls inside it. The choice persists per
browser.

#### Scenario: A fixed past interval scopes the pages

- **WHEN** the operator picks yesterday 14:00 to yesterday 16:00 in Custom
  and applies it
- **THEN** Overview draws that interval, the Logs list shows only rows
  between the two ends, and Usage titles its summary with the interval

#### Scenario: A torn or backwards range is refused

- **WHEN** the operator applies Custom with one end empty or with the end
  before the start
- **THEN** the dialog stays open and says to pick a start before the end

#### Scenario: A preset clears the custom dates

- **WHEN** dates were typed and the operator then picks a rolling preset
- **THEN** the dates clear and the preset governs the interval

### Requirement: Filters carries week, month and all-time periods

The Filters Time section SHALL carry **This week** (from Monday 00:00),
**This month** (from the first, 00:00) and **All time** beside the rolling
presets. The Logs list, the Usage page and the Reviews list honour them in
full. The Overview answers at most the last 24 h of whatever interval is
chosen, and its panel labels name the window it actually drew.

#### Scenario: All time covers the ledger

- **WHEN** All time is chosen and the Usage page is open
- **THEN** the summary covers the whole retained ledger and equals the
  top bar's all-time token figure

#### Scenario: Overview draws only the tail of a long period

- **WHEN** This month is chosen
- **THEN** Overview draws at most its last 24 h and the window label names
  what it drew, while Logs and Usage cover the whole month

#### Scenario: The week bound is local Monday

- **WHEN** This week is chosen on a Thursday
- **THEN** Logs, Usage and Reviews count from Monday 00:00 browser-local

### Requirement: Reviews list is scoped by the shared Filters

The Reviews list SHALL apply the shared Filters: a review shows when it
belongs to a selected tenant, model or backend (a review carries one of
each) and its time falls inside the chosen interval. The page's own text
search and its Pending/Finished control stay page-local. When any filter
departs from the defaults, the toolbar carries a scope chip naming the
scope, as the Logs page does, and clicking it opens the Filters dialog.

#### Scenario: The interval hides older reviews

- **WHEN** a Custom interval ending before a finished review's time is
  applied
- **THEN** that review leaves the list, and the text search still filters
  what remains

#### Scenario: One tenant narrows the list

- **WHEN** Filters selects a single tenant
- **THEN** only that tenant's reviews are listed and the chip names the
  scope

#### Scenario: Default filters leave the page as before

- **WHEN** no filter departs from the defaults
- **THEN** every review is listed and no chip shows, as today

### Requirement: Queued requests show stall reasons

Every waiting request in Activity (List and Details) SHALL show its stall-reason label (e.g. "Engine busy", "Slot held for a tool call") as a badge, its tooltip SHALL carry the numbers behind it (busy slots, averages, token counts, seconds), and a request evicted earlier SHALL be marked as such. Labels follow the spec table; tooltips show the request's own values.

#### Scenario: Tooltip explains the wait

- **WHEN** the operator hovers a waiting request badged "Engine busy"
- **THEN** the tooltip lists busy slots now, the recent average, the class average and the limit

#### Scenario: Every code has its label and tooltip

- **WHEN** the proxy declines dispatch for any of the stall codes
- **THEN** the badge shows that code's label from the spec table ("Waiting in line", "All slots busy", "Slot kept for a follow-up", "Paused for top priority", "Not enough cache room", "Prefill too long for now", …) and the tooltip its numbers

### Requirement: Engine card shows the lease board and waste

A lease-mode backend's card SHALL show one chip per slot with its lease state (ACTIVE / HELD with predicted return / PARKED with remaining grace / FREE) and session tag, the engine's waste for the 1 min, 15 min and 1 h windows, KV headroom from the cache model, and — when the prompt-cache entry limit is the binding warm limit — a line saying so with the suggested `HALOGEN_CACHE_ENTRIES`.

#### Scenario: Slot states at a glance

- **WHEN** an engine has one generating turn, one tool wait and two parked leases inside grace
- **THEN** the card shows one ACTIVE, one HELD with the predicted return, and two PARKED chips with remaining grace

### Requirement: background joins the priority mark and cycle

The priority mark SHALL have a distinct shape and hue for `background` (recessive, below `low`), the click control SHALL cycle normal → high → top → low → background → normal, and the Overview status counter SHALL count background like low.

#### Scenario: Cycling reaches background

- **WHEN** the operator clicks a session's priority icon while it shows low
- **THEN** it becomes background and the tooltip names the class

### Requirement: Overview shows running reviews

The overview payload SHALL list the reviews running on the backends. A
running review SHALL draw its own pill on that backend's Capacity row and
SHALL count as an occupied slot in the free counts and the status line; it
SHALL draw a row in the Activity graph and a unit in Details; the legend
SHALL key it. Clicking its pill or row SHALL open that review on the
Reviews page.

#### Scenario: A running review occupies its slot

- **WHEN** an automatic review starts on a backend with free slots
- **THEN** the Capacity row shows a review pill, one fewer free pill, and
  the status line counts the review's slot as used

#### Scenario: The review reads in Activity and Details

- **WHEN** a review runs
- **THEN** Activity shows a row marked `review` under its backend (or user,
  in user grouping) with a growing live segment, and Details shows a unit
  whose line names the prompt, model and elapsed time

#### Scenario: A review pill opens the review

- **WHEN** the operator clicks a review pill or Activity row
- **THEN** the Reviews page opens showing that review

### Requirement: The Logs table fits its box

On wide screens the Logs tables SHALL stay inside their box at every window
width: no horizontal overflow, fixed column shares, long names and models
ellipsized, and the Activity cell wrapping onto further lines inside the
cell instead of forcing the table wider.

#### Scenario: No sideways scroll at a desktop width

- **WHEN** the Logs page lists long conversation rows with flags and byte
  counts on a 1280-wide window
- **THEN** no horizontal scrollbar appears and each row's Activity segments
  wrap inside the cell

#### Scenario: A narrower desktop still fits

- **WHEN** the window narrows to about 800 px (above the phone breakpoint)
- **THEN** the columns shrink with the window and the table still fits

### Requirement: Reviews open at full width

The Reviews page SHALL list reviews at full width. Picking a review SHALL
replace the list with that review at full width, led by a Back control; Back
returns to the list with the selection kept; an open running review SHALL
refresh with the poll; opening a review from elsewhere (an Overview pill, a
`#reviews/<id>` link) SHALL go straight to its full-width detail.

#### Scenario: Open a review and come back

- **WHEN** the operator picks a review and then presses Back
- **THEN** the review read at full width, and the list returned with the
  review still marked as the selection

#### Scenario: A running review updates while open

- **WHEN** a running review is open and finishes
- **THEN** its text appears without a reload or a re-pick

#### Scenario: A link opens the detail directly

- **WHEN** a review is opened from an Overview pill or a `#reviews/<id>` link
- **THEN** the page shows that review's detail, not the list

### Requirement: Models tab ranks serving backends

The Models tab SHALL list one row per model a backend lists that no rule hides everywhere: the name, a chip per serving backend (loaded and offline states visible), and a serve/hide switch for the model on every backend. Opening a row SHALL show each serving backend with its state, a per-backend hide switch, and a priority number (blank = unranked, all tie); a change SHALL persist live and steer the next requests.

#### Scenario: Ranking steers the next requests

- **WHEN** the operator gives one backend priority 1 and another priority 2 for a model
- **THEN** later requests for that model go to the priority-1 backend while it can serve

#### Scenario: Switch off hides the model everywhere

- **WHEN** a model's row switch is switched off in the Models tab
- **THEN** the model is hidden on every backend and leaves the list

### Requirement: Aliases tab edits aliases and fallback

The Aliases tab SHALL list every alias with its ranked targets, add and remove aliases, edit each in a form of model rows with priority numbers, and offer a **Fallback model** select — Off, a served model name, or an alias name. Writing aliases and the fallback SHALL go through the settings store, apply live, and migrate a flat `alias: model` entry to the ranked form on its first edit. The Settings page no longer edits aliases.

#### Scenario: A ranked alias is created

- **WHEN** the operator adds alias `code` ranking two models 1 and 2
- **THEN** a request for `code` serves the priority-1 model while it can serve

#### Scenario: The fallback select writes the setting

- **WHEN** the operator picks a model (or alias) in the Fallback model select
- **THEN** `settings.fallback_model` is written and takes effect at once

#### Scenario: A flat config alias appears

- **WHEN** `appconf.yaml` carries `alias: model` written by hand
- **THEN** the Aliases tab lists it as a one-target alias
