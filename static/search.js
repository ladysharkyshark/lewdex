// Search page: release-date range, facet pickers and infinite scroll.
// Vanilla ES2022. The only dependency is the vendored air-datepicker
// (static/vendor/air-datepicker/), loaded as a classic script before this
// module; it sets `window.AirDatepicker`. Everything works without JS: the
// typed date inputs, the hidden inputs of picked facets and the "More
// results" link are plain form fields and links.

import { infiniteScroll } from "./scroll.js";

const form = document.getElementById("search");

// ------------------------------------------------------------- dates

/** The rules of `valid_date` (src/meta/model.rs), date forms only. */
function parseDate(s) {
  const m = /^(\d{4})(?:-(\d{2})(?:-(\d{2}))?)?$/.exec(s);
  if (!m) return null;
  const year = Number(m[1]);
  if (m[2] === undefined) return { year, gran: "years" };
  const month = Number(m[2]);
  if (month < 1 || month > 12) return null;
  if (m[3] === undefined) return { year, month, gran: "months" };
  const day = Number(m[3]);
  const leap = (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
  const max = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month - 1];
  if (day < 1 || day > max) return null;
  return { year, month, day, gran: "days" };
}

/** First and last day of the period a parsed date names, as `YYYYMMDD` numbers. */
function period(d) {
  const lo = d.year * 10000 + (d.month ?? 1) * 100 + (d.day ?? 1);
  const hi = d.year * 10000 + (d.month ?? 12) * 100 + (d.day ?? 31);
  return [lo, hi];
}

const pad = (n) => String(n).padStart(2, "0");

/** Formats a picker Date at the given granularity. */
function format(date, gran) {
  const y = String(date.getFullYear()).padStart(4, "0");
  if (gran === "years") return y;
  const ym = `${y}-${pad(date.getMonth() + 1)}`;
  return gran === "months" ? ym : `${ym}-${pad(date.getDate())}`;
}

/** Shortens a typed date to a coarser granularity; never invents detail. */
function truncate(value, gran) {
  const len = { years: 4, months: 7, days: 10 }[gran];
  return value.length > len ? value.slice(0, len) : value;
}

const GRANS = ["days", "months", "years"];
const fineness = (g) => GRANS.indexOf(g); // 0 = finest

function setupDates() {
  const from = document.getElementById("date-from");
  const to = document.getElementById("date-to");
  const added = document.getElementById("date-added");
  const host = document.getElementById("date-picker");
  const grans = [...document.querySelectorAll(".daterange .granularity [data-gran]")];
  if (!from || !to || !added) return;

  const parsed = () => [from, to].map((el) => (el.value ? parseDate(el.value) : null));

  function validate() {
    for (const el of [from, to]) {
      el.setCustomValidity(
        el.value && !parseDate(el.value) ? "Use YYYY, YYYY-MM or YYYY-MM-DD with a real date." : "",
      );
    }
    const [a, b] = parsed();
    if (a && b && period(a)[0] > period(b)[1]) {
      to.setCustomValidity("The end of the range is before its start.");
    }
    // A day, or a time as other frontends send it.
    added.setCustomValidity(
      added.value && parseDate(added.value.split("T")[0])?.gran !== "days" ? "Use YYYY-MM-DD with a real date." : "",
    );
    // Beer shows a field's error by `.invalid` and its `output.invalid`.
    for (const el of [from, to, added]) {
      const field = el.closest(".field");
      const out = field?.querySelector("output.invalid");
      field?.classList.toggle("invalid", !el.validity.valid);
      if (out) out.textContent = el.validationMessage;
    }
  }

  // Granularity from what was typed: the finest of the two values.
  function inferred() {
    const gs = parsed().filter(Boolean).map((d) => d.gran);
    if (gs.length === 0) return null;
    return gs.reduce((a, b) => (fineness(a) <= fineness(b) ? a : b));
  }

  let gran = inferred() ?? "days";
  let syncing = false; // true while we push values into the picker

  const Picker = globalThis.AirDatepicker;
  const dp =
    Picker && host
      ? new Picker(host, {
          inline: true,
          range: true,
          view: gran,
          minView: gran,
          keyboardNav: true,
          // The default puts the year in an `<i>`, which Beer draws as an icon.
          navTitles: { days: "MMMM yyyy" },
          locale: {
            days: ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"],
            daysShort: ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
            daysMin: ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"],
            months: [
              "January", "February", "March", "April", "May", "June",
              "July", "August", "September", "October", "November", "December",
            ],
            monthsShort: ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"],
            today: "Today",
            clear: "Clear",
            dateFormat: "yyyy-MM-dd",
            timeFormat: "HH:mm",
            firstDay: 1,
          },
          buttons: [
            {
              content: "Clear",
              onClick: (picker) => {
                picker.clear();
                from.value = "";
                to.value = "";
                validate();
              },
            },
          ],
          onSelect: ({ date }) => {
            if (syncing) return;
            const dates = (Array.isArray(date) ? date : [date]).filter(Boolean);
            from.value = dates[0] ? format(dates[0], gran) : "";
            to.value = dates[1] ? format(dates[1], gran) : "";
            validate();
          },
        })
      : null;

  /** Pushes the typed values into the picker (silently, so no echo back). */
  function toPicker() {
    if (!dp) return;
    const toDate = (d) => new Date(d.year, (d.month ?? 1) - 1, d.day ?? 1);
    const ds = parsed().filter(Boolean).map(toDate);
    syncing = true;
    try {
      dp.clear({ silent: true });
      if (ds.length) {
        dp.selectDate(ds, { silent: true });
        dp.setViewDate(ds[0]);
      }
    } finally {
      syncing = false;
    }
  }

  function setGran(next, { rewrite }) {
    gran = next;
    for (const b of grans) {
      b.setAttribute("role", "radio");
      b.setAttribute("aria-checked", String(b.dataset.gran === gran));
      b.classList.toggle("active", b.dataset.gran === gran); // Beer's selected segment
    }
    if (rewrite) {
      // Widening drops detail the picker can no longer show.
      for (const el of [from, to]) if (parseDate(el.value)) el.value = truncate(el.value, gran);
      validate();
    }
    if (dp) {
      dp.update({ minView: gran, view: gran }, { silent: true });
      toPicker();
    }
  }

  for (const b of grans) {
    b.type = "button"; // never submit the form
    b.addEventListener("click", (e) => {
      e.preventDefault();
      setGran(b.dataset.gran, { rewrite: true });
    });
  }

  added.addEventListener("input", validate);
  for (const el of [from, to]) {
    el.addEventListener("input", () => {
      validate();
      toPicker();
    });
    // Once a value is finished (blur or Enter), the picker follows its
    // granularity: typing `2024` shows years. Not on every keystroke, which
    // would flick through years and months while a full date is typed.
    el.addEventListener("change", () => {
      const g = parseDate(el.value)?.gran;
      if (g && g !== gran) setGran(g, { rewrite: false });
    });
  }

  validate();
  setGran(gran, { rewrite: false });
}

// ------------------------------------------------------------- facets

function setupFacet(facet) {
  const field = facet.dataset.field;
  const param = facet.dataset.param;
  const input = facet.querySelector(".facet-input");
  const list = facet.querySelector(".suggestions");
  const picked = facet.querySelector(".picked");
  if (!field || !param || !input || !list || !picked) return;

  let timer = 0;
  let controller = null;
  let active = -1;
  let options = []; // [{ value, count, el }]

  const pickedValues = () =>
    new Set([...picked.querySelectorAll(`input[type=hidden][name="${CSS.escape(param)}"]`)].map((i) => i.value));

  // The list is a Beer menu, shown by `.active` (its field has `data-ui`, so
  // Beer's focus rule leaves it alone).
  const show = (open) => list.classList.toggle("active", open);

  function close() {
    show(false);
    list.replaceChildren();
    options = [];
    active = -1;
    input.setAttribute("aria-expanded", "false");
    input.removeAttribute("aria-activedescendant");
  }

  function highlight(i) {
    options[active]?.el.setAttribute("aria-selected", "false");
    active = i;
    const o = options[active];
    if (o) {
      o.el.setAttribute("aria-selected", "true");
      o.el.scrollIntoView({ block: "nearest" });
      input.setAttribute("aria-activedescendant", o.el.id);
    } else {
      input.removeAttribute("aria-activedescendant");
    }
  }

  function addPicked(value) {
    if (pickedValues().has(value)) return;
    const li = document.createElement("li");
    const hidden = document.createElement("input");
    hidden.type = "hidden";
    hidden.name = param;
    hidden.value = value;
    // The same input chip as the server renders (picked_chip in http.rs).
    const remove = document.createElement("button");
    remove.type = "button";
    remove.className = "chip unpick";
    remove.setAttribute("aria-label", `Remove ${value}`);
    remove.title = `Remove ${value}`;
    const label = document.createElement("span");
    label.textContent = value;
    const icon = document.createElement("i");
    icon.setAttribute("aria-hidden", "true");
    icon.textContent = "close";
    remove.append(label, icon);
    li.append(hidden, remove);
    picked.append(li);
  }

  function pick(i) {
    const o = options[i];
    if (!o) return;
    addPicked(o.value);
    input.value = "";
    close();
    input.focus();
  }

  function render(values) {
    const have = pickedValues();
    list.replaceChildren();
    options = [];
    active = -1;
    for (const { value, count } of values) {
      if (typeof value !== "string" || have.has(value)) continue;
      const li = document.createElement("li");
      li.id = `${list.id}-${options.length}`;
      li.setAttribute("role", "option");
      li.setAttribute("aria-selected", "false");
      const name = document.createElement("span");
      name.className = "max";
      name.textContent = value;
      const n = document.createElement("span");
      n.className = "count";
      n.textContent = String(Number(count) || 0);
      li.append(name, n);
      const i = options.length;
      li.addEventListener("mousedown", (e) => e.preventDefault()); // keep focus
      li.addEventListener("click", () => pick(i));
      list.append(li);
      options.push({ value, count, el: li });
    }
    const open = options.length > 0;
    show(open);
    input.setAttribute("aria-expanded", String(open));
  }

  async function suggest() {
    controller?.abort();
    controller = new AbortController();
    const params = new URLSearchParams(new FormData(form));
    params.delete("after");
    params.delete("partial");
    // Half typed, it would be refused.
    if (!document.getElementById("date-added")?.validity.valid) params.delete("added_since");
    params.set("field", field);
    params.set("prefix", input.value);
    try {
      const res = await fetch(`/search/facets?${params}`, {
        signal: controller.signal,
        headers: { Accept: "application/json" },
      });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const body = await res.json();
      render(Array.isArray(body?.values) ? body.values : []);
    } catch (err) {
      if (err.name !== "AbortError") {
        console.warn("facet suggestions:", err);
        close();
      }
    }
  }

  input.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(suggest, 150);
  });
  input.addEventListener("focus", () => {
    clearTimeout(timer);
    timer = setTimeout(suggest, 150);
  });
  input.addEventListener("blur", () => {
    clearTimeout(timer);
    controller?.abort();
    close();
  });
  input.addEventListener("keydown", (e) => {
    switch (e.key) {
      case "ArrowDown":
        e.preventDefault();
        if (!list.classList.contains("active")) suggest();
        else highlight(Math.min(active + 1, options.length - 1));
        break;
      case "ArrowUp":
        e.preventDefault();
        highlight(Math.max(active - 1, 0));
        break;
      case "Enter":
        // Picking, or typing into a picker, never submits the form.
        if (active >= 0) {
          e.preventDefault();
          pick(active);
        } else if (input.value) {
          e.preventDefault();
        }
        break;
      case "Escape":
        if (list.classList.contains("active")) {
          e.preventDefault();
          close();
        }
        break;
    }
  });

  picked.addEventListener("click", (e) => {
    const btn = e.target.closest(".unpick");
    if (!btn || !picked.contains(btn)) return;
    btn.closest("li")?.remove();
    input.focus();
  });
}

// ------------------------------------------------------------- wire up

if (form) {
  // Sort order and direction apply at once (the filters wait for Apply).
  for (const select of form.querySelectorAll(".searchhead select")) {
    select.addEventListener("change", () => form.requestSubmit());
  }
  setupDates();
  for (const facet of form.querySelectorAll(".facet")) setupFacet(facet);
}

const results = document.getElementById("results");
if (results) infiniteScroll(results, "a.more[data-next]");
