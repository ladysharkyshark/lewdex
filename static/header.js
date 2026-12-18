// The menu bar on narrow screens: the search icon opens the search box over
// the bar, the back arrow (or Escape) closes it. Wide screens always show
// the box and never see either button.

const bar = document.getElementById("top");
const form = document.getElementById("headsearch");
const open = bar?.querySelector("[data-search-open]");
const close = form?.querySelector("[data-search-close]");

if (bar && form && open && close) {
  const input = form.querySelector("input[name=q]");
  const set = (on) => {
    bar.classList.toggle("searching", on);
    open.setAttribute("aria-expanded", String(on));
    if (on) input.focus();
    else open.focus();
  };
  open.addEventListener("click", () => set(true));
  close.addEventListener("click", () => set(false));
  form.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && bar.classList.contains("searching")) set(false);
  });
}

// On the search page the header box is the page's query box: submitting it
// goes through the page's form, so the sort order and filters stay.
const page = document.getElementById("search");
if (form && page && location.pathname === "/search") {
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    page.elements.q.value = form.elements.q.value;
    page.requestSubmit();
  });
}
