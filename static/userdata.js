// Likes, dislikes and the private orgasm log: the buttons under a video or
// photo (views: userdata::http::bar) and the delete buttons on /me/log.
// The file travels in the request body, never the URL.

const post = (url, body) =>
  fetch(url, {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-PornVault-Request": "1" },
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
