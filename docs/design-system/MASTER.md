# chaos Interface System

**Status:** Active
**Scope:** SvelteKit console
**Source of truth:** `apps/web/src/app.css` and `apps/web/src/lib/components/`

## Direction

chaos is an operational control plane. The interface is a command window floating in a dark red dusk.

- Dark mode is a window (`#111217`) over a near-black wallpaper with a visible red-dusk gradient; light mode is a warm paper canvas with the same red signal.
- Red (`--accent`) is light and signal only: focus rings, the active-route bar, live and negative states. Never a large fill.
- Borders are hairlines (`--window-stroke`, `--line`) plus a 1px top highlight (`--highlight-top`) on floating surfaces. Shadows are reserved for modal layers, toasts, and the mobile drawer.
- Radius: 6px tags and keycaps, 9px controls and rows, 12px panels, 18px modal windows.
- System UI typography is used for reading speed. Monospace is limited to identifiers, paths, addresses, keys, and numbers.
- Status is never communicated by color alone. Every state has an icon and text.
- Controls remain stable in size during hover, loading, validation, and localization.

## Tokens

| Role | Token | Light | Dark |
|---|---|---|---|
| Canvas / wallpaper | `--canvas` | `#f5f2f0` | `#08090b` |
| Window surface | `--surface` | `#ffffff` | `#111217` |
| Raised surface | `--surface-raised` | `#ffffff` | `#1b1c1e` |
| Subtle surface | `--surface-subtle` | `#f1edeb` | `#18191a` |
| Hover surface | `--surface-hover` | `#e9e4e1` | `#1e2023` |
| Selected row | `--surface-selected` | `rgba(23,24,26,.06)` | `rgba(255,255,255,.07)` |
| Inverse surface | `--surface-inverse` | `#17181a` | `#e9eaec` |
| Primary text | `--ink` | `#17181a` | `#f4f4f6` |
| Muted text | `--ink-muted` | `#5c5f63` | `#b2b6ba` |
| Faint text | `--ink-faint` | `#8a8d91` | `#7c8084` |
| Border | `--line` | `#e4dfdc` | `#242728` |
| Strong border | `--line-strong` | `#b8b2ae` | `#3a3d40` |
| Window outline | `--window-stroke` | `rgba(142,140,144,.34)` | `rgba(142,140,144,.2)` |
| Accent (signal) | `--accent` | `#d33f44` | `#ff6363` |
| Accent soft | `--accent-soft` | `rgba(211,63,68,.12)` | `rgba(255,99,99,.14)` |
| Focus | `--focus` | `var(--accent)` | `var(--accent)` |
| Positive | `--ok` | `#2f7d55` | `#59d499` |
| Warning | `--warn` | `#96620a` | `#ffc533` |
| Negative | `--bad` | `#c0392f` | `#ff6363` |
| Small radius | `--radius-sm` | `6px` | `6px` |
| Default radius | `--radius-md` | `9px` | `9px` |
| Panel radius | `--radius-lg` | `12px` | `12px` |
| Window radius | `--radius-window` | `18px` | `18px` |
| Sidebar | `--sidebar-width` | `15rem` | `15rem` |
| Content limit | `--content-width` | `76rem` | `76rem` |

Spacing follows a 4px base through `--space-1` to `--space-12`.

## Typography

- UI: system sans stack from `--font-ui` (adds PingFang SC for CJK).
- Technical data: monospace stack from `--font-mono`; keys and numbers use tabular figures.
- Page title: 1.6rem / 700 weight / -0.02em tracking.
- Section title: 0.88rem / 650 weight.
- Control text: 0.8rem / 650 weight.
- Labels: 0.66-0.75rem / 650 weight.
- Letter spacing is otherwise zero. Uppercase is restricted to short navigation and technical labels.

## Layout

- Desktop uses a 15rem fixed sidebar and a centered 76rem content area.
- Mobile uses a 3.5rem sticky top bar and an off-canvas navigation drawer.
- Pages use `.page-stack` for vertical rhythm and `.page-grid` for 12-column composition.
- Data tables collapse into labeled row blocks below 720px.
- Sticky save bars remain above the viewport edge and stack their actions on narrow screens.
- No section may depend on horizontal scrolling except a desktop data table as a last-resort overflow container.

## Component Contracts

| Component | Purpose | Required states |
|---|---|---|
| `AppLogo` | Product mark and wordmark | Full, compact |
| `ActionLink` | Link styled as a command | Primary, secondary, ghost, small |
| `AuthShell` | Shared login/setup frame | Loading, form, API error |
| `Button` | All button commands | Primary, secondary, ghost, danger, loading, disabled, icon-only |
| `ConfirmDialog` | Destructive or discard confirmation | Open, busy, cancel, confirm |
| `EmptyState` | Empty resource or filtered result | Icon, title, description, optional action |
| `Field` | Label, control, hint, and validation ownership | Default, optional, hint, invalid |
| `LoadingState` | Section or page loading feedback | Label and reduced-motion-safe spinner |
| `Metric` | Dashboard summary value | Positive, negative, neutral |
| `MultiSelect` | Compact multi-value picker with chips and searchable list | Empty, selected chips, open panel, search, clear, disabled |
| `Notice` | Optional inline feedback (prefer Toast for operation results) | Info, success, error, dismissible |
| `PageHeader` | Page identity and primary commands | Metadata, title, description, actions |
| `PasswordInput` | Password entry with visibility control | Hidden, visible, disabled |
| `ResourceToolbar` | Search, resource count, and refresh controls | Empty search, filtered search, refresh, disabled |
| `SearchInput` | Resource filtering | Empty, populated, clear, disabled |
| `Section` | Bordered functional region | Header, actions, count, flush body |
| `SegmentedControl` | Small mutually exclusive view switch | Selected, unselected, counted |
| `Status` | Textual operational state | Positive, negative, warning, neutral |
| `TableFrame` | Stable table boundary and overflow | Desktop table, responsive row blocks |
| `Toggle` | Binary setting | On, off, focused, disabled |
| `Toast` / `ToastViewport` | Global operation and status notifications | Info, success, warning, error, dismissible, optional action, auto-dismiss by tone |

## Feature Components

| Component | Ownership |
|---|---|
| `RoutingRuleEditor` | Ordered rule creation, enablement, duplication, movement, target selection, and deletion |
| `NamedEndpointEditor` | Ordered DNS upstream names and addresses |
| `GroupDraftEditor` | Group selection, policy fields, multi-group node membership, and weights |
| `FlowPreview` | Read-only topology verification using `@xyflow/svelte` |

Feature components must use the UI primitives above. They do not introduce independent palettes, button styles, notices, or confirmation behavior.

## Interaction Rules

### Async operations

- Loading state is scoped to the affected control or row when possible.
- A row refresh must not disable unrelated rows.
- Success and failure feedback use global `Toast` (`toast.success` / `toast.error` / `toast.warning` / `toast.info`) via `ToastViewport` in the root layout.
- Success toasts auto-dismiss (~4s). Warning and error toasts default to manual dismiss (`duration: 0`).
- Durable conditions (e.g. needs republish) use a stable toast `id` and are dismissed when the condition clears.
- `Notice` remains available for rare page-local inline copy but is not the default for save/apply/delete outcomes.
- User input is preserved after a failed request.
- A bulk import keeps failed links in the editor for correction and retry.

### Drafts and saving

- Routing, DNS, group membership, and orchestration use local drafts.
- Dirty state is visible in both the page header context and sticky save bar.
- Reloading a dirty document requires confirmation.
- Browser unload protection is enabled while a draft is dirty.
- Validation runs before persistence and before Apply.
- Orchestration saves group drafts first, then routing, then optionally applies the runtime configuration.

### Destructive actions

- Native `confirm()` is not used.
- Delete and stop actions use `ConfirmDialog` with the affected resource named in the copy.
- Deleting a referenced group assigns its rule references to an explicit replacement and leaves routing dirty for review.

### Selection and editing

- Dragging is never the only way to edit.
- Nodes can belong to multiple groups.
- Resource tables expose row actions as icon buttons with accessible labels and tooltips.
- Search filters locally and communicates an empty-filter result separately from an empty resource.
- Ordered rules always provide keyboard-accessible move buttons.

### Orchestration

The workflow has three stages:

1. Groups and members.
2. Ordered routing rules and fallback.
3. Validation, topology review, save, and Apply.

The topology canvas is a read-only verification surface. It supports pan and zoom but does not imply that moving or connecting nodes persists configuration.

## Copy

- Use direct labels: "Save changes", "Apply configuration", "Delete node".
- Avoid slogans, ornamental technical jargon, fake metrics, and explanatory feature copy.
- Buttons describe commands, not destinations or benefits.
- Errors explain what failed and retain server detail for dae operational failures.
- English and Simplified Chinese catalogs must contain identical keys.

## Accessibility

- Every icon-only control has an `aria-label` and `title`.
- Focus uses a visible 2px accent outline; inputs add a soft accent ring.
- Interactive targets are at least 30px high; primary controls are at least 36px high.
- Status includes text and an icon, never color alone.
- Modal layers support Escape and backdrop cancellation when not busy.
- `prefers-reduced-motion` reduces animation and transition durations.
- Contrast must meet WCAG AA for normal text.
- A single `--ambient` layer carries the red-dusk wallpaper; it stays behind the shell and must never reduce text contrast.

## Verification

Before handoff:

- Run `pnpm --dir apps/web check`.
- Run `pnpm --dir apps/web build`.
- Verify 1440px, 1024px, 768px, and 375px viewports.
- Exercise login/setup, resource import, row refresh/test, delete confirmation, draft discard, orchestration save, and save-and-apply.
- Check for untranslated keys, horizontal overflow, clipped labels, and controls that resize during loading.
- Scan source: colors come from tokens in `apps/web/src/app.css`; no new literal colors in components.
