# 0021. Build the console on one design system: the Operations console look

- Status: accepted
- Date: 2026-11-29

## Context

The Phase 1 console worked but looked plain. Phase 2 adds incidents, alerting, channels,
routing, mutes, schedules and probe profiles, so the look had to be settled first, or each
screen would be built twice. Three directions were mocked with synthetic data (Control room,
Operations console, Timeline first) and the owner chose one whole: the **Operations console**,
a sidebar of sections, calm neutral surfaces, cards and tables, and a strong typographic
hierarchy.

The readability rules carried over and constrain every choice: a 16 px base with a text-size
control (16, 18 or 20 px at the root), light and dark themes, full keyboard navigation, status
never shown by colour alone, amber marks at 3:1, unknown as a neutral, and the strict Content
Security Policy of [0005](0005-static-spa-console.md) (`style-src 'self'`: no inline style
elements).

## Decision

**Tokens.** Every colour, size, radius, shadow and duration is a token in `web/src/styles.css`,
and components use only the semantic names (`bg-surface`, `text-muted`, `border-line`), so a
theme is a change to that file alone. Colours are OKLCH, light in `:root` and dark in `.dark`:

- surfaces, back to front: `background`, `sidebar`, `surface` (cards), `surface-raised` (a
  table's header row); lines: `line` divides, `line-strong` is the edge of a control;
- text: `foreground`, `muted`; action: `accent`, `accent-foreground`, `accent-soft`, `focus`,
  `danger`;
- status: `status-up`, `status-degraded`, `status-down`, `status-unknown`, each with a `tint-*`
  for the badge or callout that carries it; and `advisory`;
- `stale`, the grey of a status mark the page cannot vouch for (not live; see below);
- `overlay`, the page dimmed behind a modal dialog (black at 45 % in both themes today). It
  carries no meaning, so it has no contrast pairing; it is a token so a theme can change it and
  no component draws a raw palette colour (`styles.test.ts` fails on any Tailwind palette
  colour in a component).

The type scale is in rem so the text-size control scales all of it: xs 0.75, label 0.8125, sm
0.875, base 1, heading 1.0625, lg 1.125, xl 1.25, title 1.75, figure 2. Nothing a reader needs
is under 0.75rem. Radius: sm 0.3rem for controls, md 0.5rem, lg 0.625rem for cards and dialogs.
Elevation: `card` sits just off the page, `popover` floats well above it. Motion: 120 ms on one
standard easing, turned off under `prefers-reduced-motion`. Layout: the sidebar is 15rem wide
and a page at most 96rem.

**Primitives.** `web/src/components/ui/` holds wrappers in the shadcn style, each marked with a
`data-slot`. Base UI gives behaviour and accessibility for dialog, alert dialog, select, tabs,
tooltip, menu and toast; table, card, badge, button (primary, outline, ghost, danger), input,
native select, checkbox, field and skeleton are our own markup. A card header is a `div`, so
the app's own header stays the only `banner`. New screens compose these, never raw Base UI or
one-off classes.

**Shell.** One layout that folds, decided by a container query on the shell at 76rem, measured
in the reader's own rem. At 76rem or wider the header is a sidebar the height of the window;
narrower, it is a bar across the top. Because the breakpoint is in rem, the largest text size
on a 1440 px laptop (76rem is 1520 px at a 20 px root) gets the top bar, so tables keep their
width and every label stays in words. Both forms stick while the page scrolls, so the live
state in them stays in view. The navigation is Overview, Streams and Settings; Incidents and
Alerting join with their screens. A section's entry is current on every page below it
(`aria-current="true"`), and the skip link is fixed above the header. One entry at most is
current: Streams opens a part of the overview (`/#streams`), so it is never the page itself,
which the router would otherwise mark beside Overview. While the header is a bar across the
top, the shell sets the page's `scroll-padding-top` to the bar's measured height (it wraps onto
more rows in a narrow window), so whatever is scrolled into view (focus moved by Shift+Tab, the
skip link's target, `/#streams`) lands below the bar, not under it.

**CSPProvider.** Base UI writes one rule (hiding a scrollbar) in a `<style>` element of its
own, which the policy refuses. The app is wrapped in Base UI's `CSPProvider` with
`disableStyleElements`, and that rule lives in `styles.css` as `.base-ui-disable-scrollbar`.
The policy is not loosened: `'unsafe-inline'` would let any injected style in, and a static
app served by nginx has no per-response nonce to give. The browser tests run the build under
the production policy (`vite preview` sends the one `nginx.conf` sets), so a style the policy
blocks fails them.

**Status, unknown and advisories.** A status is always its icon shape and its word as well as
its colour. Unknown means the monitor cannot see, which is not an outage of the stream, so its
colour is a neutral grey (chroma 0.041 light, 0.035 dark; `styles.test.ts` holds it at 0.05 or
less and the three verdicts above 0.1), and its pill has a dashed edge, so the shape too sets
it apart from a verdict. Advisories are never a status: they have their own hue (223 light,
211 dark, which no status or link uses), an information icon, and on an overview row an
outlined count tag, never a status's tint. Each endpoint's advisories region is named by its
own heading and its endpoint's ("Advisories Endpoint primary"), so a page with several
endpoints has distinct landmarks.

**Not live.** While the page is not live (stale, or reloading after a resync) every status in a
`NotLive` region, the overview's all-clear included, says "as of" its moment and is drawn in
tokens, never faded: its icon, pill edge and strip cells in `stale` (a neutral grey, quieter
than every live mark), its word in `muted`, no tint behind a pill. The first look faded them
with opacity and greyscale; measured in Chrome on a card it failed: pill words 4.35 to 4.40
light (5.77 to 6.00 dark), icons 2.32 to 3.36 light (2.73 to 4.29 dark), strip cells at 40 %
2.12 light (1.90 dark). Drawn in the tokens they measure 7.72 light and 6.79 dark for the words,
3.95 light and 4.41 dark for icons and cells, on a card; the lowest pairings are in the table.

**Contrast.** Measured from the tokens with the WCAG formula, at the lowest pairing over every
surface named (`src/styles.test.ts` asserts each line in both themes):

| Pairing | Needs | Light | Dark |
|---|---|---|---|
| Body text on every panel, tint and accent-soft | 4.5 | 15.28 | 12.29 |
| Muted text on the same | 4.5 | 6.66 | 5.66 |
| Link and accent text on every panel | 4.5 | 6.80 | 8.00 |
| Error text on every panel and the down tint | 4.5 | 4.94 | 5.78 |
| Primary button text on accent | 4.5 | 7.90 | 9.14 |
| Focus ring on every panel | 3 | 6.80 | 8.00 |
| Control edge (line-strong) on every panel | 3 | 3.14 | 3.02 |
| Up mark: every panel / its own tint | 3 | 4.33 / 4.58 | 9.15 / 9.25 |
| Degraded (amber) mark: every panel / its own tint | 3 | 4.33 / 4.58 | 9.57 / 9.47 |
| Down mark: every panel / its own tint | 3 | 4.94 / 5.09 | 5.78 / 6.20 |
| Unknown mark: every panel / its own tint | 3 | 4.11 / 4.24 | 5.14 / 5.14 |
| Advisory mark on background, surface and raised | 3 | 4.78 | 8.83 |
| Placeholder (muted at 85 %) on an input | 4.5 | 5.21 | 5.28 |
| Not-live mark (stale) on every panel, tint and accent-soft | 3 | 3.40 | 3.67 |
| Not-live word (muted) on the same | 4.5 | 6.66 | 5.66 |

The panels are `background`, `sidebar`, `surface` and `surface-raised`.

**Checks that hold it.** `src/styles.test.ts` measures the table above, that the type scale
is all rem, and that no component draws a Tailwind palette colour. The e2e suite runs axe (WCAG
2.0, 2.1 and 2.2 A and AA, plus best practice) on every page in both themes at 16 and 20 px and
fails on any violation (`e2e/accessibility.spec.ts`). It also scans what a settled page does
not show: the Display menu open, the delete confirmation open, the overview and a stream not
live, and the agents after a failed read. The Display menu opens inside the header (its
popup's portal is the `banner`), so its items sit in a landmark like its trigger. The suite
walks every page with Tab from the top and with Shift+Tab from the last control, at both sizes,
requiring a visible focus outline at every stop, none under the top bar, and every control
reached; it also checks that the skip link moves focus to `main` with the page's heading clear
of the bar, and that Streams opens its list clear of it (`e2e/keyboard.spec.ts`). Both first
check that the stored theme and text size took (the `dark` class and the root font size), with
the app's own storage key, so a preference the app stops reading cannot leave them measuring
light at 16 px.

**Deferred.** The Control room wall view and the Timeline first lanes are not adopted now;
they return as an option with wall mode and charts in PR 2.10. The new screens are built on
this system in their own PRs: incidents and alerting in 2.7a and 2.7b, probe profiles in
2.0c.5.

## Consequences

New screens compose the primitives and inherit both themes, the text sizes and the checks. A
regression in contrast, focus, landmarks or the policy fails a test rather than waiting for a
reader to find it.

Every new colour needs a token and a pairing in `styles.test.ts`. A Base UI upgrade can add
style-element rules, which then need porting to `styles.css`; the browser tests catch it as a
policy error. The axe and keyboard checks add 88 browser tests.

Revisit if a wall display needs a denser layout than cards and tables (PR 2.10), or if a text
size above 20 px is added (check the 76rem fold at that size).
