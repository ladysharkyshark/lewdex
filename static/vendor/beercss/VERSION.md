# Beer CSS (vendored)

- Package: `beercss` **5.0.3**, MIT (see `LICENSE`, copied from the package).
- Upstream: https://github.com/beercss/beercss, https://www.beercss.com
- Tarball: https://registry.npmjs.org/beercss/-/beercss-5.0.3.tgz
- Registry integrity (`dist.integrity`), checked against the downloaded tarball:
  `sha512-d451Q/em0v+QJdymVPs9RP7tKwJbZiyv8TfvSeNT4ikbz65DJZu/rCwQllA5BHdQyn3g0yMW+QPQSQa2JYAz2A==`
- Vendored 2026-12-19 from `dist/cdn/`:
  - `beer.min.css`, upstream sha256 `9415a6ee147efc95a8713e2c1a3c8c387c7f78c6b34ada6dc309ef0d18f34de7`,
    with one change: each `@font-face` lists a jsdelivr URL after the local
    font, and browsers try (and the CSP blocks, with a console error) those
    URLs on every page, so they are cut out with
    `sed -i -E 's#,url\(https://cdn\.jsdelivr\.net/npm/beercss@5\.0\.3/dist/cdn/material-symbols-[a-z]+\.woff2\) format\("woff2"\)##g' beer.min.css`.
    Result sha256 `4a4b6e4883562436091f2c243f996843092d48c5329f020734cecb5ddf9a672f`;
    the file has no other `https://` URL. A test checks it stays that way.
  - `material-symbols-outlined.woff2` sha256 `03b6140920800c51082ba3e8dfef47a8658e223878c64cc3ef1ac5f37d519e1a`
    (Google's Material Symbols Outlined, Apache-2.0, see `LICENSE-material-symbols`,
    copied from https://github.com/google/material-design-icons)
- Not vendored: `beer.min.js` (nothing needs it yet: menus open by
  `:focus-within` or our `popover`, and light/dark follows the device through
  `static/style.css`), the Rounded/Sharp/Subset fonts, the `.shape` SVGs, and
  `material-dynamic-colors` (no dynamic colours, #84).

`src/beer.rs` compiles both files into the binary and serves them at
`/static/vendor/beercss/<version>/…` with a one-year immutable cache.

No package manager is used. To update: download the new tarball, check its
integrity against the registry, copy the two files, re-run the `sed` above, bump `beer::VERSION`
and the two URLs in `src/beer.rs`, and update this note.
