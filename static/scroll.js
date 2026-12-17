// Infinite scroll over server-rendered pages. Vanilla ES2022, no dependencies.
// Shared by search results and folder browsing: keep it free of anything
// specific to either page.
//
// The page ends with a plain link to the next page (the "sentinel"), so paging
// works without JS. With JS, when the sentinel comes within 1500 px of the
// viewport, `href + "&partial=1"` is fetched. The server answers with an HTML
// fragment holding the next cards and, unless that was the last page, a new
// sentinel. The cards are appended to `container` and the old sentinel is
// replaced by the new one (or removed). One request is in flight at a time.

import { attachPreviews } from "/static/preview.js";

/**
 * @param {Element} container where the cards go (e.g. `#results`)
 * @param {string} sentinelSelector e.g. `a.more[data-next]`
 * @returns {{ stop(): void }} stops observing and aborts a pending request
 */
export function infiniteScroll(container, sentinelSelector) {
  let busy = false;
  let controller = null;
  let sentinel = document.querySelector(sentinelSelector);

  const io = new IntersectionObserver(
    (entries) => {
      if (entries.some((e) => e.isIntersecting)) loadMore();
    },
    { rootMargin: "1500px" },
  );

  async function loadMore() {
    if (busy || !sentinel) return;
    busy = true;
    controller = new AbortController();
    const current = sentinel;
    try {
      const url = new URL(current.href, location.href);
      url.searchParams.set("partial", "1");
      const res = await fetch(url, {
        signal: controller.signal,
        headers: { Accept: "text/html" },
      });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const tpl = document.createElement("template");
      tpl.innerHTML = await res.text(); // our own server's escaped HTML
      const next = tpl.content.querySelector(sentinelSelector);
      next?.remove();
      container.append(...tpl.content.querySelectorAll(".card"));
      attachPreviews(container);
      io.unobserve(current);
      if (next) {
        current.replaceWith(next);
        sentinel = next;
        io.observe(next);
      } else {
        current.remove();
        sentinel = null;
      }
    } catch (err) {
      // Leave the plain link in place: clicking it still works.
      if (err.name !== "AbortError") console.warn("infinite scroll:", err);
      io.unobserve(current);
      sentinel = null; // stop auto-loading; no retry loop
    } finally {
      busy = false;
      controller = null;
    }
    // A short page may leave the new sentinel already in range; the observer
    // only fires on changes, so check once more.
    if (sentinel && inRange(sentinel)) loadMore();
  }

  function inRange(el) {
    const r = el.getBoundingClientRect();
    return r.top < innerHeight + 1500 && r.bottom > -1500;
  }

  if (sentinel) io.observe(sentinel);
  return {
    stop() {
      io.disconnect();
      controller?.abort();
    },
  };
}
