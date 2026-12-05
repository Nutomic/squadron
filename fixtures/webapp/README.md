# fixture webapp

A deliberately tiny static web project the Squadron Lab targets in tests and
e2e runs. Real structure (header, a runs list, a form), no build step, no
external dependencies — every asset is self-hosted and relative.

## Files

- `index.html` — header, `#runs-list` list, `#run-form` form.
- `styles.css` — plain CSS, referenced relatively.
- `app.js` — form handler that appends entries to `#runs-list`.

## Serving

Any static file server on `$PORT` works; there is nothing to build. From this
directory:

```sh
PORT=8080 npx serve .        # or any static server
python3 -m http.server 8080  # zero-dependency alternative
```

The lab lanes must bind loopback only (see the implementer prompt
constraints); the harness discovers the listening port itself.

## Bug variant

`../webapp-broken/` is the same project with a deliberately broken button
(the script references a misspelled element id, so a JavaScript error kills
the handler and the form does nothing). Implementer prompts and self-heal
runs target that variant: a run has something concrete to improve.
