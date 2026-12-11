# Dashboard redesign: design

Date: 2026-12-11. Status: implemented.

## Intent

The user did not like how the dashboard looked or felt. It worked, but the
page was close to unstyled browser defaults: a flat header with the raw
configuration path, tabs as plain text, every button the same, health and
state as plain words, and forms with no visual hierarchy. The goal is a
page that reads at a glance and feels like an operator console, without
changing what it does.

## Goals

- One visual system: tokens (colours, radius, shadows, focus ring) and the
  shared look of fields, buttons, tables, cards, pills and dialogs in
  `ui/src/app.css`. Components keep only their layout.
- Navigation that is always visible: a column of sections with icons on a
  wide screen, a scrolling row on a narrow one.
- Each page names its section and says in one line what it is for.
- States visible at a glance: coloured pills (green, amber, red) that keep
  their word, so colour is never the only signal.
- One obvious action per screen: a filled primary button ("New host",
  "Save and reload", "Create user"); removals in red.
- Light and dark themes, both tuned.

## Non-goals

- New features, new endpoints, new configuration keys.
- Changing texts, labels or roles that the tests and the documentation name.

## Anti-goals (kept from the 2026-11-20 web UI design)

- Anything loaded from another site: no web font, no icon package. Icons are
  inline SVG.
- Inline `style=` attributes: the CSP is `style-src 'self'`.
- New npm dependencies.

## Approaches

1. **Restyle in place, global design system (chosen).** Tokens and shared
   components in `app.css`, the shell rewritten in `App.svelte`, scoped
   duplicates (fields and buttons styled five times) removed. Keeps all logic
   and tests; smallest diff for the biggest visual change.
2. Adopt a component library (Skeleton, shadcn-svelte, Tailwind). Rejected:
   new dependencies, larger bundle, and a rewrite of every component for no
   functional gain.
3. Rewrite the UI. Rejected: the logic (sessions, 401 handling, schema
   driven forms) is tested and sound; only the look was the problem.

## Decisions (made by the builder, open to change)

- Palette: neutral greys with one indigo accent (`#3b5bdb`, `#7c9bff` in
  dark), semantic green, amber and red.
- System font stack; monospace for addresses and TOML.
- The tablist is vertical on a wide screen (`aria-orientation` follows the
  layout through `matchMedia`); Up and Down move like Left and Right.
- The editor's "Form | TOML" radios look like a switch; the radios stay for
  the keyboard and the tests.
- The save bar of an editor is sticky at the bottom of the card.
