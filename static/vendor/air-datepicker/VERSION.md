# air-datepicker (vendored)

- Package: `air-datepicker` **3.6.0**, MIT (see `LICENSE`; the npm package
  declares MIT in `package.json` and its README but ships no licence file, so
  the standard MIT text is reproduced here with the author from `package.json`).
- Upstream: https://github.com/t1m0n/air-datepicker, https://air-datepicker.com
- Tarball: https://registry.npmjs.org/air-datepicker/-/air-datepicker-3.6.0.tgz
- Registry integrity (`dist.integrity`), checked against the downloaded tarball:
  `sha512-+txUkqa949rXBJDmkQAIb/GehZECJYF4rm9XJxVYtEX22C9WvBpE/XwCUQZBopKIkpg4ycAySJ9lH3JOg9qQTw==`
- Vendored 2026-12-17, files copied unmodified from the package root:
  - `air-datepicker.js` (UMD build; as a classic script it sets `window.AirDatepicker`)
    sha256 `24be9285f8a7b00ec14ca94a954f54383ea6a507067f7d3c3f1c2c2280462185`
  - `air-datepicker.css` sha256 `110391f897ba0abc6c563bc8d1e7afa135b26955ae57a5fc0a1228e79c394f73`
- Not vendored: `locale/*.js` (CommonJS modules). `static/search.js` passes the
  English locale object inline.

No package manager is used. To update, download the new tarball, check its
integrity against the registry, copy the two files and update this note.
