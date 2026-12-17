# Scalar (vendored)

The script of the `/api-docs` page, embedded into the binary and served at `/api-docs/scalar.js`.

| | |
|---|---|
| Package | `@scalar/api-reference` 1.88.2, `dist/browser/standalone.js` |
| Source | <https://registry.npmjs.org/@scalar/api-reference/-/api-reference-1.88.2.tgz> |
| SHA-256 of `standalone.js` | `cef5faa07280c84f72a1a88009da94900b34b67bcf725fb0483d0337d29faf83` |
| Licence | MIT (`LICENSE`); bundled code: `THIRD_PARTY_NOTICES` |

Check: `gunzip -c standalone.js.gz | sha256sum`.

Update: take the three files from the new version's package, compress the script with
`gzip -9n standalone.js`, change the table. Then open `/api-docs` with the network blocked: a new
version may add requests to other hosts (switch them off in `src/http/api_docs.html`).
