// Likes, dislikes, the private orgasm log and watch history: the buttons
// under a video or photo (views: userdata::http::bar), what the player
// reports, and the delete buttons on /me/log and /me/history.
// The file travels in the request body, never the URL.

const post = (url, body) =>
  fetch(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });

const bar = document.querySelector(".userbar");
if (bar) {
  const path = bar.dataset.path;
  const totals = bar.querySelector("[data-totals]");
  const likes = bar.querySelector("[data-likes]");
  const dislikes = bar.querySelector("[data-dislikes]");
  const show = (r) => {
    for (const b of bar.querySelectorAll("[data-vote]")) {
      b.setAttribute("aria-pressed", String(b.dataset.vote === r.vote));
    }
    const hidden = r.likes === null || r.dislikes === null;
    // Below the minimum the counts stay empty; the tooltip says why.
    likes.textContent = hidden ? "" : String(r.likes);
    dislikes.textContent = hidden ? "" : String(r.dislikes);
    const note = `Ratings show after ${r.min_votes} votes`;
    if (hidden) totals.title = note;
    else totals.removeAttribute("title");
    for (const b of bar.querySelectorAll("[data-vote]")) {
      const what = b.dataset.vote === "like" ? "Like" : "Dislike";
      b.title = hidden ? `${what} · ${note}` : what;
    }
  };
  for (const b of bar.querySelectorAll("[data-vote]")) {
    b.addEventListener("click", async () => {
      // Pressing the pressed button takes the vote back.
      const vote = b.getAttribute("aria-pressed") === "true" ? "none" : b.dataset.vote;
      b.disabled = true;
      try {
        const r = await post("/api/rating", { path, vote });
        if (r.ok) show(await r.json());
      } finally {
        b.disabled = false;
      }
    });
  }
  const came = bar.querySelector("[data-came]");
  came?.addEventListener("click", async () => {
    came.disabled = true;
    try {
      const r = await post("/api/came", { path });
      if (r.ok) {
        const { count } = await r.json();
        came.querySelector("[data-came-count]").textContent = String(count);
        came.title = `Logged ${count}× for this ${bar.dataset.kind} (only you can see this)`;
        came.classList.remove("pop");
        void came.offsetWidth; // restart the animation
        came.classList.add("pop");
      }
    } finally {
      came.disabled = false;
    }
  });
}

for (const t of document.querySelectorAll(".orgasmlog time[datetime]")) {
  t.textContent = new Date(t.dateTime).toLocaleString();
}

for (const b of document.querySelectorAll("[data-delete-id]")) {
  b.addEventListener("click", async () => {
    b.disabled = true;
    const r = await post("/api/came/delete", { id: b.dataset.deleteId, at: b.dataset.deleteAt });
    if (r.ok) b.closest("li").remove();
    else b.disabled = false;
  });
}

document.querySelector("[data-clear-log]")?.addEventListener("click", async (e) => {
  if (!e.currentTarget.dataset.armed) {
    // Two clicks, no dialog: the second one deletes.
    e.currentTarget.dataset.armed = "1";
    e.currentTarget.querySelector("span").textContent = "Click again to delete everything";
    return;
  }
  const r = await post("/api/came/clear");
  if (r.ok) location.reload();
});

// Watch history (#52): the player reports where it is while it plays, and
// when it pauses, ends or the page goes away; the server decides what that
// means. With a resume spot, the video starts there, and "Start over" goes
// back to the beginning.
//
// `data-started-pct` and `data-watched-pct` are the shares past which the
// server counts the video as started and as watched. Past them, that is also
// noted in this tab's sessionStorage: Back shows a listing as the browser
// kept it, and preview.js adds the mark the listing was rendered without.
const WATCHED = "watched"; // path -> "started" | "watched"; also in preview.js
const video = bar?.hasAttribute("data-record") ? document.querySelector(".viewer video") : null;
if (video) {
  const path = bar.dataset.path;
  const EVERY_MS = 15_000;
  let last = 0;
  const report = (beacon) => {
    const duration = video.duration;
    if (!Number.isFinite(duration) || duration <= 0) return;
    last = Date.now();
    const pct = (video.currentTime / duration) * 100;
    if (pct >= Number(bar.dataset.startedPct)) {
      const seen = JSON.parse(sessionStorage.getItem(WATCHED) ?? "{}");
      if (pct >= Number(bar.dataset.watchedPct)) seen[path] = "watched";
      else seen[path] ??= "started";
      sessionStorage.setItem(WATCHED, JSON.stringify(seen));
    }
    const body = JSON.stringify({ path, position: video.currentTime, duration });
    if (beacon) {
      // Leaving the page: fetch may be cut off, a beacon isn't.
      navigator.sendBeacon("/api/watch", new Blob([body], { type: "application/json" }));
    } else {
      fetch("/api/watch", { method: "POST", headers: { "Content-Type": "application/json" }, body, keepalive: true });
    }
  };
  video.addEventListener("timeupdate", () => {
    if (!video.paused && Date.now() - last >= EVERY_MS) report(false);
  });
  video.addEventListener("pause", () => report(false));
  video.addEventListener("ended", () => report(false));
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden" && video.currentTime > 0) report(true);
  });
  const resume = Number(bar.dataset.resume);
  if (resume > 0) {
    const seek = () => {
      video.currentTime = resume;
      const again = document.createElement("button");
      again.type = "button";
      again.className = "border small start-over";
      again.innerHTML = '<i aria-hidden="true">replay</i><span>Start over</span>';
      again.addEventListener("click", () => {
        video.currentTime = 0;
        again.remove();
      });
      video.closest(".viewer").append(again);
      setTimeout(() => again.remove(), 10_000);
    };
    if (video.readyState >= 1) seek();
    else video.addEventListener("loadedmetadata", seek, { once: true });
  }
}

for (const t of document.querySelectorAll(".watchlog time[datetime]")) {
  t.textContent = new Date(t.dateTime).toLocaleString();
}

for (const b of document.querySelectorAll("[data-unwatch-id]")) {
  b.addEventListener("click", async () => {
    b.disabled = true;
    const r = await post("/api/history/delete", { id: b.dataset.unwatchId });
    if (r.ok) {
      sessionStorage.removeItem(WATCHED);
      b.closest("li").remove();
    } else b.disabled = false;
  });
}

document.querySelector("[data-clear-history]")?.addEventListener("click", async (e) => {
  if (!e.currentTarget.dataset.armed) {
    // Two clicks, no dialog: the second one deletes.
    e.currentTarget.dataset.armed = "1";
    e.currentTarget.querySelector("span").textContent = "Click again to clear everything";
    return;
  }
  const r = await post("/api/history/clear");
  if (r.ok) {
    sessionStorage.removeItem(WATCHED);
    location.reload();
  }
});
