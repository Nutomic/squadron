# fixture webapp — BROKEN variant

Same structure as `../webapp/` with one deliberate bug, so a lab run has
something concrete to improve:

- `app.js` looks up `submt-btn` but the markup ids the button `submit-btn`.
  `button` is `null`, `addEventListener` throws an uncaught `TypeError` on
  every load, and the Queue run button does nothing.

Everything else (structure, ids, styles, serving) is identical to the
healthy fixture. Serving works the same way: any static server on `$PORT`,
e.g. `python3 -m http.server 8080`.

The healthy fixture stays bug-free for baseline/DOM-gate use; the lab's
implementer prompts target copies of this variant.
