// Folder browsing: infinite scroll plus in-place re-sorting. Vanilla ES2022,
// no dependencies.
//
// Changing a select in `form[data-browse]` refetches the first page for the
// new settings and swaps the grid's contents rather than reloading; the kind
// chips and the address bar follow. Without JS the form's Apply button and
// the plain "Load more" link do the same with full page loads.

import { infiniteScroll } from "/static/scroll.js";

const grid = document.getElementById("items");
const form = document.querySelector("form[data-browse]");
if (grid) {
  const scroll = infiniteScroll(grid, "a.more[data-next]");
  form?.addEventListener("change", (e) => {
    if (e.target instanceof HTMLSelectElement) applySettings(scroll);
  });
}

/** The form as a query string for page one: no cursor, no `partial`. */
function formQuery() {
  const params = new URLSearchParams(new FormData(form));
  params.delete("after");
  params.delete("partial");
  return params;
}

/** Points each kind chip at the new settings, keeping its own kind. */
function updateChips(params) {
  for (const chip of document.querySelectorAll(".chips a.chip[data-kind]")) {
    const query = new URLSearchParams();
    if (chip.dataset.kind) query.set("kind", chip.dataset.kind);
    for (const [k, v] of params) if (k !== "kind") query.append(k, v);
    chip.setAttribute("href", `?${query}`);
  }
}

async function applySettings(scroll) {
  const params = formQuery();
  const page = new URL(location.href);
  page.search = params.toString();
  const outcome = await scroll.replace(page);
  if (outcome === "stale") return; // a later change superseded this one
  if (outcome === "failed") {
    // What the form would do without JS: load the full page.
    location.assign(page);
    return;
  }
  if (grid.children.length > 0) document.querySelector("p.empty")?.remove();
  updateChips(params);
  history.replaceState(history.state, "", page);
}
