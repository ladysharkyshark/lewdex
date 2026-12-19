// Metadata editor: progressive enhancement for the server-rendered form on the
// item page. Vanilla ES2022, no dependencies. The server re-validates everything;
// the client-side normalisation below is only a convenience.
//
// Server data is only ever written with textContent / DOM APIs, never innerHTML.

// ---------------------------------------------------------------- pure helpers

/** Split pasted/typed text on commas and newlines into trimmed, non-empty tokens. */
export function splitTokens(text) {
  return String(text ?? "")
    .split(/[,\n\r]+/)
    .map((s) => s.trim())
    .filter(Boolean);
}

/** Collapse runs of whitespace and trim. */
export function collapse(s) {
  return String(s ?? "").split(/\s+/).filter(Boolean).join(" ");
}

export const normTag = (s) => collapse(s).toLowerCase();
export const normPerformer = collapse;

/**
 * Append `tokens` (already split) to `list`, normalising each and skipping
 * duplicates (case-insensitive). Existing entries are kept verbatim.
 * Returns the same array when nothing was added.
 */
export function mergeUnique(list, tokens, norm) {
  const seen = new Set(list.map((x) => norm(x).toLowerCase()));
  let out = list;
  for (const raw of tokens) {
    const v = norm(raw);
    const key = v.toLowerCase();
    if (!v || seen.has(key)) continue;
    seen.add(key);
    if (out === list) out = list.slice();
    out.push(v);
  }
  return out;
}

/**
 * Case- and accent-insensitive comparison key: drops combining marks (like
 * the server's `TextFold`) and lower-cases.
 */
export function foldKey(s) {
  return collapse(s).normalize("NFD").replace(/\p{Mn}/gu, "").normalize("NFC").toLowerCase();
}

/**
 * Picks completion suggestions for `typed` from `known` ({value, count}
 * entries, any order). Ranking, best first: the whole name starts with what
 * was typed, then any word in it does, then it merely contains it; within a
 * rank more common names come first, then alphabetical. Names whose key is in
 * `exclude` (already added) are skipped. Nothing is suggested for blank input.
 */
export function rankSuggestions(known, typed, exclude = new Set(), limit = 8) {
  const q = foldKey(typed);
  if (!q) return [];
  const hits = [];
  for (const entry of known) {
    const value = typeof entry?.value === "string" ? entry.value : "";
    const key = foldKey(value);
    if (!key || exclude.has(key)) continue;
    let rank;
    if (key.startsWith(q)) rank = 0;
    else if (key.split(/[\s\-_.'’]+/).some((w) => w.startsWith(q))) rank = 1;
    else if (key.includes(q)) rank = 2;
    else continue;
    hits.push({ value, count: Number(entry.count) || 0, rank });
  }
  hits.sort((a, b) => a.rank - b.rank || b.count - a.count || a.value.localeCompare(b.value));
  return hits.slice(0, limit);
}

/** Same format as the server's `views::human`. */
export function humanSize(bytes) {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let v = Number(bytes) || 0;
  if (v < 1024) return `${v} B`;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v.toFixed(1)} ${units[i]}`;
}

/** Same format as the server's `cover_info_line`. */
export function coverInfoLine(c) {
  if (!c) return "No cover image";
  const parts = [c.mime, `animated: ${c.animated ? "yes" : "no"}`];
  if (c.width && c.height) parts.push(`${c.width}\u00d7${c.height}`);
  parts.push(humanSize(c.bytes));
  return parts.join(" \u00b7 ");
}

/** A readable message for a failed API response. */
export function describeError(status, body) {
  const msg = body && typeof body.error === "string" ? body.error : "";
  switch (status) {
    case 400:
      return msg || "The server rejected the request.";
    case 403:
      return "Editing is not allowed here.";
    case 404:
      return "That file no longer exists.";
    case 409:
      return "This file changed on disk.";
    case 415:
      return msg || "This file type cannot be edited.";
    case 422:
      return msg || "The file could not be read, so nothing was changed.";
    default:
      if (status >= 500) return msg ? `The server failed to save: ${msg}` : "The server failed to save. Try again.";
      return msg || `Unexpected response (${status}).`;
  }
}

const str = (v) => String(v ?? "").replace(/\r\n/g, "\n").trim();
const orNull = (v) => (v === "" ? null : v);

// ---------------------------------------------------------------- chip input

class ChipField {
  constructor(root, norm, onchange) {
    this.root = root;
    this.norm = norm;
    this.onchange = onchange;
    this.list = root.querySelector(".chiplist");
    this.input = root.querySelector("input");
    // Server-rendered values are kept verbatim so a clean form stays clean.
    this.items = [...this.list.querySelectorAll("li[data-value]")].map((li) => li.dataset.value);
    this.#bind();
    const box = root.querySelector(".suggestions");
    if (box && root.dataset.suggest) this.suggester = new Suggester(this, box, root.dataset.suggest);
  }

  #bind() {
    const { root, input, list } = this;
    root.addEventListener("click", (e) => {
      const btn = e.target.closest?.(".chip-x");
      if (btn) {
        const li = btn.closest("li");
        const idx = [...list.children].indexOf(li);
        if (idx >= 0) this.removeAt(idx);
        input.focus();
      } else if (e.target === root || e.target === list) {
        input.focus();
      }
    });
    input.addEventListener("keydown", (e) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (this.suggester?.key(e)) return;
      if (e.key === "Enter" || e.key === ",") {
        e.preventDefault();
        this.commit();
      } else if (e.key === "Backspace" && input.value === "" && this.items.length) {
        e.preventDefault();
        this.removeAt(this.items.length - 1);
      }
    });
    // Mobile keyboards often do not report "," in keydown; split here as well.
    input.addEventListener("input", (e) => {
      if (e.isComposing) return;
      if (/[,\n\r]/.test(input.value)) {
        const parts = input.value.split(/[,\n\r]/);
        const rest = parts.pop();
        this.add(parts.join(","));
        input.value = rest.trimStart();
      }
      this.suggester?.update();
      this.onchange?.();
    });
    input.addEventListener("paste", (e) => {
      const text = e.clipboardData?.getData("text");
      if (text && /[,\n\r]/.test(text)) {
        e.preventDefault();
        this.add(input.value + text);
        input.value = "";
      }
    });
    input.addEventListener("blur", () => {
      this.suggester?.close();
      this.commit();
    });
  }

  /** Items currently shown (pending text is not included until committed). */
  get value() {
    return this.items.slice();
  }

  get pending() {
    return this.input.value.trim() !== "";
  }

  set(items) {
    this.items = Array.isArray(items) ? items.map(String) : [];
    this.input.value = "";
    this.render();
  }

  add(text) {
    const next = mergeUnique(this.items, splitTokens(text), this.norm);
    if (next !== this.items) {
      this.items = next;
      this.render();
      this.onchange?.();
    }
  }

  commit() {
    const text = this.input.value;
    this.input.value = "";
    if (text.trim()) this.add(text);
    else if (text) this.onchange?.();
    this.suggester?.update();
  }

  removeAt(i) {
    this.items = this.items.filter((_, j) => j !== i);
    this.render();
    this.onchange?.();
  }

  render() {
    const lis = this.items.map((v) => {
      const li = document.createElement("li");
      li.className = "chip";
      li.dataset.value = v;
      const text = document.createElement("span");
      text.className = "chiptext";
      text.textContent = v;
      // Same markup as views::chip_field: a Beer icon button.
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "transparent circle chip-x";
      btn.setAttribute("aria-label", `Remove ${v}`);
      const icon = document.createElement("i");
      icon.setAttribute("aria-hidden", "true");
      icon.textContent = "close";
      btn.append(icon);
      li.append(text, btn);
      return li;
    });
    this.list.replaceChildren(...lis);
  }
}

/**
 * Completion dropdown for a ChipField. The list of known values is fetched
 * once, on first focus, and matched locally with `rankSuggestions`. Arrow keys
 * move through the list, Enter or Tab takes the highlighted entry, Escape
 * closes it; with nothing highlighted Enter adds the typed text as before.
 */
class Suggester {
  #known = null; // [{ value, count }] once loaded
  #loading = null;
  #options = []; // [{ value, el }]
  #active = -1;

  constructor(field, box, url) {
    this.field = field;
    this.box = box;
    this.url = url;
    field.input.addEventListener("focus", () => this.#load(), { once: true });
  }

  #load() {
    this.#loading ??= fetch(this.url, { headers: { Accept: "application/json" } })
      .then((res) => {
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        return res.json();
      })
      .then((body) => {
        this.#known = Array.isArray(body?.values) ? body.values : [];
        if (document.activeElement === this.field.input) this.update();
      })
      .catch((err) => {
        console.warn("performer suggestions:", err);
        this.#known = [];
      });
  }

  /** Re-matches against what is typed now. */
  update() {
    if (!this.#known) return;
    const { field, box } = this;
    const have = new Set(field.items.map(foldKey));
    const hits = rankSuggestions(this.#known, field.input.value, have);
    this.#options = hits.map(({ value }, i) => {
      const li = document.createElement("li");
      li.id = `${box.id}-${i}`;
      li.setAttribute("role", "option");
      li.setAttribute("aria-selected", "false");
      li.textContent = value;
      li.addEventListener("mousedown", (e) => e.preventDefault()); // keep focus
      li.addEventListener("click", () => this.#pick(i));
      return { value, el: li };
    });
    box.replaceChildren(...this.#options.map((o) => o.el));
    this.#active = -1;
    field.input.removeAttribute("aria-activedescendant");
    const open = this.#options.length > 0;
    box.hidden = !open;
    field.input.setAttribute("aria-expanded", String(open));
  }

  close() {
    this.#options = [];
    this.#active = -1;
    this.box.hidden = true;
    this.box.replaceChildren();
    this.field.input.setAttribute("aria-expanded", "false");
    this.field.input.removeAttribute("aria-activedescendant");
  }

  #highlight(i) {
    this.#options[this.#active]?.el.setAttribute("aria-selected", "false");
    this.#active = i;
    const o = this.#options[i];
    if (o) {
      o.el.setAttribute("aria-selected", "true");
      o.el.scrollIntoView({ block: "nearest" });
      this.field.input.setAttribute("aria-activedescendant", o.el.id);
    } else {
      this.field.input.removeAttribute("aria-activedescendant");
    }
  }

  #pick(i) {
    const o = this.#options[i];
    if (!o) return;
    this.field.input.value = "";
    this.close();
    this.field.add(o.value);
    this.field.input.focus();
  }

  /** Handles a keydown on the input; true when it was consumed. */
  key(e) {
    if (this.box.hidden) return false;
    const n = this.#options.length;
    switch (e.key) {
      case "ArrowDown":
        this.#highlight((this.#active + 1) % n);
        break;
      case "ArrowUp":
        this.#highlight(this.#active <= 0 ? n - 1 : this.#active - 1);
        break;
      case "Enter":
      case "Tab":
        if (this.#active < 0) return false;
        this.#pick(this.#active);
        break;
      case "Escape":
        this.close();
        break;
      default:
        return false;
    }
    e.preventDefault();
    return true;
  }
}

// ---------------------------------------------------------------- editor

function init(form) {
  const $ = (id) => document.getElementById(id);
  const api = form.dataset.api;
  const coverBase = form.dataset.coverBase;
  const previewBase = form.dataset.previewBase;
  const fieldset = $("meta-fields");
  const saveBtn = $("save-btn");
  const revertBtn = $("revert-btn");
  const statusEl = $("save-status");
  const toasts = $("toasts");
  const banner = $("conflict-banner");
  if (!api || !fieldset || !saveBtn || !revertBtn) return;

  const title = $("f-title");
  const date = $("f-date");
  const description = $("f-description");
  const source = $("f-source");
  const perfRoot = form.querySelector('[data-chipfield="performers"]');
  const tagRoot = form.querySelector('[data-chipfield="tags"]');
  if (!title || !date || !description || !source || !perfRoot || !tagRoot) return;

  const state = {
    etag: form.dataset.etag || null,
    saving: false,
    conflict: false,
    justSaved: false,
    leaving: false,
    baseline: null,
    staging: false,
  };
  /** The picture slots (see "covers" below), by `data-cover-slot` and in page order. */
  const slots = {};
  const allSlots = [];

  const performers = new ChipField(perfRoot, normPerformer, () => changed("performers"));
  const tags = new ChipField(tagRoot, normTag, () => changed("tags"));

  // ---- values

  const read = () => ({
    title: str(title.value),
    performers: performers.value,
    date: str(date.value),
    tags: tags.value,
    description: str(description.value),
    source: str(source.value),
  });

  const sameValues = (a, b) =>
    a.title === b.title &&
    a.date === b.date &&
    a.description === b.description &&
    a.source === b.source &&
    a.performers.length === b.performers.length &&
    a.performers.every((v, i) => v === b.performers[i]) &&
    a.tags.length === b.tags.length &&
    a.tags.every((v, i) => v === b.tags[i]);

  function write(m) {
    title.value = m.title ?? "";
    date.value = m.date ?? "";
    description.value = m.description ?? "";
    source.value = m.source ?? "";
    performers.set(m.performers ?? []);
    tags.set(m.tags ?? []);
  }

  function isDirty() {
    return (
      !sameValues(read(), state.baseline) ||
      performers.pending ||
      tags.pending ||
      allSlots.some((s) => s.edit.action !== "keep")
    );
  }

  // ---- UI state

  function updateUi() {
    const dirty = isDirty();
    saveBtn.disabled = !dirty || state.saving || state.conflict || state.staging;
    revertBtn.disabled = !dirty || state.saving;
    form.setAttribute("aria-busy", state.saving ? "true" : "false");
    let text = "No changes";
    if (state.saving) text = "Saving\u2026";
    else if (state.conflict) text = "Out of date";
    else if (state.staging) text = "Preparing cover\u2026";
    else if (dirty) text = "Unsaved changes";
    else if (state.justSaved) text = "All changes saved";
    statusEl.textContent = text;
    statusEl.classList.toggle("is-dirty", dirty && !state.saving);
  }

  function changed(field) {
    state.justSaved = false;
    if (field) clearError(field);
    updateUi();
  }

  // ---- errors

  const errorEl = (f) => form.querySelector(`[data-error-for="${f}"]`);

  function setError(field, message) {
    const el = errorEl(field);
    if (!el) return false;
    el.textContent = message;
    el.hidden = false;
    const wrap = el.closest("[data-field]");
    wrap?.classList.add("has-error");
    // Beer shows the error output in place of the hint.
    wrap?.querySelector(".field")?.classList.add("invalid");
    const control = wrap?.querySelector("input, textarea");
    control?.setAttribute("aria-invalid", "true");
    return true;
  }

  function clearError(field) {
    const el = errorEl(field);
    if (!el) return;
    el.textContent = "";
    el.hidden = true;
    const wrap = el.closest("[data-field]");
    wrap?.classList.remove("has-error");
    wrap?.querySelector(".field")?.classList.remove("invalid");
    wrap?.querySelector("input, textarea")?.removeAttribute("aria-invalid");
  }

  const clearAllErrors = () => form.querySelectorAll("[data-error-for]").forEach((el) => clearError(el.dataset.errorFor));

  // ---- toasts

  function toast(message, kind = "info", ms) {
    if (!toasts) return;
    const el = document.createElement("div");
    el.className = `toast ${kind}`;
    el.textContent = message;
    toasts.append(el);
    while (toasts.children.length > 4) toasts.firstElementChild.remove();
    const life = ms ?? (kind === "error" ? 9000 : 3500);
    setTimeout(() => el.remove(), life);
  }

  // ---- provenance hints

  function updateProvenance(snapshot) {
    form.querySelectorAll("[data-prov-for]").forEach((el) => {
      const f = el.dataset.provFor;
      const from = snapshot?.provenance?.[f];
      const to = snapshot?.write_targets?.[f];
      if (from && to && from !== to) {
        const code = document.createElement("code");
        code.textContent = from;
        el.replaceChildren("from ", code, " (fallback)");
        el.hidden = false;
      } else {
        el.replaceChildren();
        el.hidden = true;
      }
    });
    form.querySelectorAll(".writes").forEach((el) => {
      const f = el.closest("[data-field]")?.dataset.field;
      const to = snapshot?.write_targets?.[f];
      if (!to) return;
      const code = document.createElement("code");
      code.textContent = to;
      el.replaceChildren("writes to ", code);
    });
  }

  // ---- covers: the still ("cover") and the animated preview ("preview")

  for (const section of form.querySelectorAll("[data-cover-slot]")) {
    const name = section.dataset.coverSlot;
    const el = (part) => $(`${name}-${part}`);
    const slot = {
      name,
      section,
      base: name === "preview" ? previewBase : coverBase,
      word: name === "preview" ? "preview" : "cover",
      none: section.querySelector(".cover-empty")?.textContent ?? "None",
      img: el("img"),
      empty: el("empty"),
      badge: el("badge"),
      info: el("info"),
      choose: el("choose"),
      gen: el("gen"),
      sidecar: el("sidecar"),
      remove: el("remove"),
      undo: el("undo"),
      file: el("file"),
      progress: el("progress"),
      bar: el("progress")?.querySelector("progress"),
      ptext: el("progress-text"),
      stored: null, // CoverInfo of the stored picture (or {line}), or null
      edit: { action: "keep" }, // keep | remove | set{token, previewUrl, info}
    };
    if (slot.img && slot.empty && slot.badge && slot.info && slot.choose && slot.remove && slot.undo && slot.file) {
      slots[name] = slot;
      allSlots.push(slot);
    }
  }
  const renderCovers = () => allSlots.forEach(renderSlot);

  function storedUrl(slot) {
    const v = state.etag ? `?v=${encodeURIComponent(state.etag)}` : "";
    return `${slot.base}${v}`;
  }

  function setImg(slot, src) {
    if (slot.img.getAttribute("src") !== src) slot.img.setAttribute("src", src);
    slot.img.hidden = false;
    slot.empty.hidden = true;
  }

  function renderSlot(slot) {
    const c = slot.edit;
    slot.badge.hidden = c.action === "keep";
    slot.undo.hidden = c.action === "keep";
    if (c.action === "set") {
      setImg(slot, c.previewUrl);
      slot.badge.textContent = "Not saved yet";
      slot.info.textContent = coverInfoLine(c.info);
      slot.remove.disabled = false;
    } else if (c.action === "remove") {
      slot.img.hidden = true;
      slot.empty.hidden = false;
      slot.empty.textContent = `The ${slot.word} will be removed`;
      slot.badge.textContent = "Removal not saved yet";
      slot.info.textContent = `The ${slot.word} is removed when you save.`;
      slot.remove.disabled = true;
    } else if (slot.stored) {
      setImg(slot, storedUrl(slot));
      slot.info.textContent = slot.stored.line ?? coverInfoLine(slot.stored);
      slot.remove.disabled = false;
    } else {
      slot.img.hidden = true;
      slot.empty.hidden = false;
      slot.empty.textContent = slot.none;
      slot.info.textContent = slot.none;
      slot.remove.disabled = true;
    }
    const busy = state.saving || state.staging;
    slot.choose.disabled = busy;
    if (slot.gen) slot.gen.disabled = busy;
    if (slot.sidecar) slot.sidecar.disabled = busy;
    slot.undo.disabled = state.saving;
    if (busy) slot.remove.disabled = true;
  }

  const setProgress = (slot, frac, text) => {
    if (!slot?.progress) return;
    slot.progress.hidden = frac === null;
    if (frac === null) return;
    if (slot.bar) {
      if (frac < 0) slot.bar.removeAttribute("value");
      else slot.bar.value = Math.round(frac * 100);
    }
    if (slot.ptext) slot.ptext.textContent = text ?? "";
  };

  function uploadCover(slot, file) {
    return new Promise((resolve, reject) => {
      const xhr = new XMLHttpRequest();
      xhr.open("POST", "/api/cover-stage");
      xhr.setRequestHeader("Content-Type", file.type || "application/octet-stream");
      xhr.setRequestHeader("X-PornVault-Request", "1");
      xhr.upload.onprogress = (e) => {
        if (!e.lengthComputable) return;
        if (e.loaded >= e.total) setProgress(slot, -1, "Processing image\u2026");
        else setProgress(slot, e.loaded / e.total, `Uploading ${Math.round((e.loaded / e.total) * 100)}%`);
      };
      xhr.onload = () => {
        let body = null;
        try {
          body = JSON.parse(xhr.responseText);
        } catch {
          /* not JSON */
        }
        resolve({ status: xhr.status, body });
      };
      xhr.onerror = () => reject(new Error("network"));
      xhr.onabort = () => reject(new Error("aborted"));
      xhr.send(file);
    });
  }

  /** Stages an uploaded image; it lands in the slot that fits it (see `staging`). */
  async function stageCover(slot, file) {
    if (!slot || state.staging || state.saving) return;
    clearError(slot.name);
    if (file.type && !file.type.startsWith("image/")) {
      setError(slot.name, "That file is not an image.");
      return;
    }
    await staging(slot, 0, "Uploading 0%", () => uploadCover(slot, file), "The upload failed. Check your connection and try again.");
  }

  /** Stages the picture the server generates from the video (`still` or `animated`). */
  async function stageGenerated(slot, variant) {
    if (!slot || state.staging || state.saving) return;
    clearError(slot.name);
    const label = {
      animated: "Generating preview\u2026 (this can take a minute)",
      sidecar: "Loading sidecar image\u2026",
    }[variant] ?? "Generating still\u2026";
    await staging(slot, -1, label, async () => {
      const resp = await fetch(`/api/cover-generate/${variant}${coverBase.replace(/^\/cover/, "")}`, {
        method: "POST",
        headers: { "X-PornVault-Request": "1" },
      });
      let body = null;
      try {
        body = await resp.json();
      } catch {
        /* not JSON */
      }
      return { status: resp.status, body };
    }, "Generating the picture failed. Check your connection and try again.");
  }

  /**
   * Runs `request` (which stages a picture) with `slot`'s progress bar
   * showing, then puts the result in the slot that fits it: an animated
   * image is the preview, anything else the cover.
   */
  async function staging(slot, frac, text, request, failure) {
    state.staging = true;
    setProgress(slot, frac, text);
    renderCovers();
    updateUi();
    try {
      const { status, body } = await request();
      if (status >= 200 && status < 300 && body?.token && body.preview_url) {
        const target = body.cover?.animated ? slots.preview : slots.cover;
        if (target) {
          clearError(target.name);
          target.edit = { action: "set", token: body.token, previewUrl: body.preview_url, info: body.cover };
          state.justSaved = false;
        } else {
          setError(slot.name, body.cover?.animated ? "This file has no animated preview." : "This file has no cover.");
        }
      } else {
        setError(slot.name, describeError(status, body));
      }
    } catch {
      setError(slot.name, failure);
    } finally {
      state.staging = false;
      setProgress(slot, null);
      renderCovers();
      updateUi();
    }
  }

  const imageFrom = (files) => [...(files ?? [])].find((f) => f.type.startsWith("image/"));
  const hasFiles = (e) => [...(e.dataTransfer?.types ?? [])].includes("Files");

  for (const slot of allSlots) {
    slot.choose.addEventListener("click", () => slot.file.click());
    slot.gen?.addEventListener("click", () => stageGenerated(slot, slot.gen.dataset.generate));
    slot.sidecar?.addEventListener("click", () => stageGenerated(slot, "sidecar"));
    slot.file.addEventListener("change", () => {
      const f = slot.file.files?.[0];
      slot.file.value = "";
      if (f) stageCover(slot, f);
    });
    slot.remove.addEventListener("click", () => {
      clearError(slot.name);
      slot.edit = { action: "remove" };
      state.justSaved = false;
      renderSlot(slot);
      updateUi();
      slot.undo.focus();
    });
    slot.undo.addEventListener("click", () => {
      clearError(slot.name);
      slot.edit = { action: "keep" };
      renderSlot(slot);
      updateUi();
      slot.choose.focus();
    });
    slot.img.addEventListener("error", () => {
      if (slot.edit.action === "keep") {
        slot.img.hidden = true;
        slot.empty.hidden = false;
        slot.empty.textContent = `The ${slot.word} could not be loaded`;
      }
    });
    const section = slot.section;
    section.addEventListener("dragover", (e) => {
      if (!hasFiles(e)) return;
      e.preventDefault();
      section.classList.add("dragging");
    });
    section.addEventListener("dragleave", (e) => {
      if (!section.contains(e.relatedTarget)) section.classList.remove("dragging");
    });
    section.addEventListener("drop", (e) => {
      if (!hasFiles(e)) return;
      e.preventDefault();
      section.classList.remove("dragging");
      const f = imageFrom(e.dataTransfer.files);
      if (f) stageCover(slot, f);
      else setError(slot.name, "Drop an image file.");
    });
  }
  if (allSlots.length) {
    // A file dropped just outside a section would navigate away and lose edits.
    for (const type of ["dragover", "drop"]) {
      window.addEventListener(type, (e) => {
        if (hasFiles(e) && !allSlots.some((s) => s.section.contains(e.target))) e.preventDefault();
      });
    }
    document.addEventListener("paste", (e) => {
      const f = imageFrom(e.clipboardData?.files);
      if (!f) return;
      e.preventDefault();
      stageCover(allSlots[0], f);
    });
  }

  // ---- server-rendered parts (info panel, heading) are refreshed from the page itself

  async function refreshServerParts() {
    try {
      const r = await fetch(location.href, {
        cache: "no-store",
        credentials: "same-origin",
        headers: { Accept: "text/html" },
      });
      if (!r.ok) return;
      const doc = new DOMParser().parseFromString(await r.text(), "text/html");
      document.title = doc.title;
      for (const id of ["crumbs", "item-head", "meta-view", "info-panel"]) {
        const fresh = doc.getElementById(id);
        const cur = document.getElementById(id);
        if (fresh && cur) cur.replaceWith(document.importNode(fresh, true));
      }
    } catch {
      /* the stale panel is harmless */
    }
  }

  // ---- save / revert

  function applyResponse(data) {
    const snap = data.snapshot ?? {};
    state.etag = data.etag ?? null;
    if (state.etag) form.dataset.etag = state.etag;
    else delete form.dataset.etag;
    write(snap.metadata ?? {});
    state.baseline = read();
    for (const slot of allSlots) {
      slot.stored = snap[slot.name] ?? null;
      slot.edit = { action: "keep" };
    }
    updateProvenance(snap);
    renderCovers();
  }

  function focusFirstError() {
    const bad = form.querySelector(".has-error");
    bad?.querySelector("input, textarea")?.focus();
  }

  function setSaving(on) {
    state.saving = on;
    fieldset.disabled = on;
    renderCovers();
    updateUi();
  }

  async function save() {
    if (state.saving || state.staging || state.conflict) return;
    performers.commit();
    tags.commit();
    if (!isDirty()) return;
    clearAllErrors();
    const v = read();
    const body = {
      expected_etag: state.etag,
      metadata: {
        title: orNull(v.title),
        performers: v.performers,
        date: orNull(v.date),
        tags: v.tags,
        description: orNull(v.description),
        source: orNull(v.source),
      },
    };
    for (const slot of allSlots) {
      const c = slot.edit;
      body[slot.name] = c.action === "set" ? { action: "set", token: c.token } : { action: c.action };
    }
    const active = document.activeElement;
    setSaving(true);
    let status = 0;
    let data = null;
    try {
      const r = await fetch(api, {
        method: "PUT",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json", "X-PornVault-Request": "1" },
        body: JSON.stringify(body),
      });
      status = r.status;
      try {
        data = await r.json();
      } catch {
        /* non-JSON body */
      }
    } catch {
      setSaving(false);
      toast("Could not reach the server. Your edits are still here; try again.", "error");
      return;
    }
    setSaving(false);
    if (status >= 200 && status < 300 && data?.snapshot) {
      applyResponse(data);
      state.justSaved = true;
      updateUi();
      toast("Saved", "ok");
      refreshServerParts().then(() => setEditing(false));
      if (data.editable === false) toast("Editing has been turned off; reload to see the read-only view.", "info", 8000);
    } else if (status === 409) {
      state.conflict = true;
      banner.hidden = false;
      updateUi();
      $("conflict-reload")?.focus();
      toast("This file changed on disk. Reload to continue.", "error");
    } else {
      const message = describeError(status, data);
      const field = data && typeof data.field === "string" ? data.field : null;
      if (field && setError(field, message)) {
        toast("Fix the highlighted field and save again.", "error");
        focusFirstError();
        return;
      }
      if (/preview/i.test(message) && slots.preview) setError("preview", message);
      else if (/cover|picture/i.test(message) && slots.cover) setError("cover", message);
      toast(message, "error");
      active?.focus?.();
    }
    if (document.activeElement === document.body) active?.focus?.();
  }

  function revert() {
    if (state.saving) return;
    write(state.baseline);
    for (const slot of allSlots) slot.edit = { action: "keep" };
    state.justSaved = false;
    clearAllErrors();
    renderCovers();
    updateUi();
    toast("Changes reverted", "info", 2000);
  }

  // ---- the pencil in the details panel opens and closes the editor

  const details = $("details");
  const toggle = $("edit-toggle");
  function setEditing(on) {
    if (!details || !toggle) return;
    details.classList.toggle("editing", on);
    toggle.setAttribute("aria-expanded", String(on));
    const label = on ? "Close the editor" : "Edit metadata";
    toggle.title = label;
    toggle.setAttribute("aria-label", label);
    if (on) title?.focus();
  }
  toggle?.addEventListener("click", () => setEditing(!details.classList.contains("editing")));

  // ---- wiring

  for (const [el, f] of [[title, "title"], [date, "date"], [description, "description"], [source, "source"]]) {
    el.addEventListener("input", () => changed(f));
  }
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    save();
  });
  revertBtn.addEventListener("click", revert);
  $("conflict-reload")?.addEventListener("click", () => {
    state.leaving = true;
    location.reload();
  });
  document.addEventListener("keydown", (e) => {
    if ((e.ctrlKey || e.metaKey) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === "s") {
      e.preventDefault();
      save();
    }
  });
  window.addEventListener("beforeunload", (e) => {
    if (state.leaving) return;
    if (isDirty() || state.saving || state.staging) {
      e.preventDefault();
      e.returnValue = "";
    }
  });

  // ---- initial state from the server-rendered markup

  state.baseline = read();
  for (const slot of allSlots) {
    // The server already rendered the info line for the stored picture; reuse its text.
    if (!slot.img.hidden) slot.stored = { line: slot.info.textContent };
  }
  updateUi();
  form.dataset.ready = "true";
}

if (typeof document !== "undefined") {
  const form = document.getElementById("meta-form");
  if (form) init(form);
}
