// Background task icon and popover. Vanilla ES2022, no dependencies.
// Beer CSS markup: see `views::status_panel`; `aria-busy` on the button
// shows its ring.
//
// The server renders the icon only for clients allowed to manage tasks.
// While the page is visible this listens on /api/status/events (one JSON
// snapshot per change) and keeps the list up to date; hidden tabs close the
// stream so they don't hold one of the browser's few connections per host.

const button = document.getElementById("status-button");
const list = document.getElementById("status-list");
const relative = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });
const absolute = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "medium" });

let source = null;
let last = null; // latest snapshot, re-rendered to keep "5 minutes ago" fresh
const rows = new Map(); // task id -> row elements

function connect() {
  if (source) return;
  source = new EventSource("/api/status/events");
  source.onmessage = (e) => render(JSON.parse(e.data));
  source.onerror = () => {
    // The browser retries on its own; a CLOSED source got a non-stream
    // answer (e.g. 404 after the policy changed) and stays closed.
    if (source?.readyState === EventSource.CLOSED) {
      source = null;
      showMessage("Status unavailable.");
    }
  };
}

function disconnect() {
  source?.close();
  source = null;
}

function ago(ms) {
  const seconds = Math.round((ms - Date.now()) / 1000);
  const steps = [
    [60, "second"],
    [60, "minute"],
    [24, "hour"],
    [Infinity, "day"],
  ];
  let value = seconds;
  for (const [size, unit] of steps) {
    if (Math.abs(value) < size) return relative.format(value, unit);
    value = Math.round(value / size);
  }
}

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function showMessage(text) {
  rows.clear();
  list.replaceChildren(el("li", "status-empty", text));
}

// One Beer list item per task: the text column (name, state, progress bar,
// detail, error) and, for tasks that can be started by hand, a Run button.
function row(task) {
  let r = rows.get(task.id);
  if (r) return r;
  r = {
    li: el("li", "status-task"),
    name: el("span", "bold"),
    state: el("span", "status-state medium-text"),
    progress: el("progress"),
    detail: el("span", "status-detail medium-text"),
    error: el("span", "status-error medium-text error-text"),
    run: null,
  };
  const text = el("div", "max");
  text.append(r.name, r.state, r.progress, r.detail, r.error);
  r.li.append(text);
  if (task.triggerable) {
    r.run = el("button", "small border");
    r.run.type = "button";
    r.run.append(icon("play_arrow"), el("span", null, "Run"));
    r.run.addEventListener("click", () => trigger(task.id, r));
    r.li.append(r.run);
  }
  rows.set(task.id, r);
  return r;
}

function icon(name) {
  const i = el("i", null, name);
  i.setAttribute("aria-hidden", "true");
  return i;
}

function update(r, task) {
  r.name.textContent = task.label;
  r.li.dataset.state = task.state;
  r.progress.hidden = task.state !== "running";
  r.error.hidden = !task.error;
  r.error.textContent = task.error ?? "";
  r.detail.hidden = !task.detail;
  r.detail.textContent = task.detail ?? "";
  r.state.removeAttribute("title");
  switch (task.state) {
    case "idle":
      r.state.textContent = "Idle";
      break;
    case "running":
      if (task.total > 0) {
        r.progress.max = task.total;
        r.progress.value = task.done;
        r.state.textContent = `Running: ${task.done} of ${task.total}`;
      } else {
        r.progress.removeAttribute("value"); // indeterminate
        r.state.textContent = "Running";
      }
      break;
    case "finished":
      r.state.textContent = `${task.error ? "Failed" : "Finished"} ${ago(task.at)}`;
      r.state.title = absolute.format(new Date(task.at));
      break;
  }
  if (r.run) r.run.disabled = task.state === "running";
}

function render(snapshot) {
  last = snapshot;
  button.setAttribute("aria-busy", String(snapshot.busy));
  button.title = snapshot.busy ? "Background tasks: working" : "Background tasks";
  if (snapshot.tasks.length === 0) {
    showMessage("No background tasks.");
    return;
  }
  const ids = new Set(snapshot.tasks.map((t) => t.id));
  for (const [id, r] of rows) {
    if (!ids.has(id)) {
      r.li.remove();
      rows.delete(id);
    }
  }
  const items = snapshot.tasks.map((task) => {
    const r = row(task);
    update(r, task);
    return r.li;
  });
  // Only touch the DOM order when it changed, so a focused button keeps focus.
  if (items.some((li, i) => list.children[i] !== li) || list.children.length !== items.length) {
    list.replaceChildren(...items);
  }
}

async function trigger(id, r) {
  r.run.disabled = true;
  try {
    const resp = await fetch(`/api/tasks/${encodeURIComponent(id)}/run`, {
      method: "POST",
      headers: { "X-PornVault-Request": "1" },
    });
    if (resp.ok) {
      render(await resp.json());
    } else if (resp.status === 409) {
      r.error.hidden = false;
      r.error.textContent = "Already running.";
    } else {
      throw new Error(`HTTP ${resp.status}`);
    }
  } catch (err) {
    r.error.hidden = false;
    r.error.textContent = `Could not start it (${err.message}).`;
    r.run.disabled = false;
  }
}

document.addEventListener("visibilitychange", () => {
  if (document.hidden) disconnect();
  else connect();
});
setInterval(() => {
  if (last && !document.hidden) render(last);
}, 30_000);
if (!document.hidden) connect();
