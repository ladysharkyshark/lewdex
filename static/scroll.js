// Infinite scroll over server-rendered pages. Vanilla ES2022, no dependencies.
// Shared by search results and folder browsing: keep it free of anything
// specific to either page.
//
// The page ends with a plain link to the next page (the "sentinel"), so paging
// works without JS. With JS, when the sentinel comes within 1500 px of the
// viewport (or is clicked), its URL is fetched with `partial=1`. The server
// answers with an HTML fragment holding the next cards and, unless that was
// the last page, a new sentinel. The cards are appended to `container` and
// the old sentinel is replaced by the new one (or removed).
//
// One request is in flight at a time. `replace(url)` (a changed sort, say)
// aborts whatever is in flight and swaps the whole list for the first page
// of `url`; every response is checked against a sequence number, so a stale
// one is never applied. New cards need no further wiring: preview.js notices
// them through its own MutationObserver.

/**
 * @param {Element} container where the cards go (e.g. `#results`)
 * @param {string} sentinelSelector e.g. `a.more[data-next]`
 */
export function infiniteScroll(container, sentinelSelector) {
  let sentinel = document.querySelector(sentinelSelector);
  let seq = 0; // bumped per request; responses for an older value are dropped
  let inflight = null; // AbortController of the current request
  let failed = false; // last load failed: let the link navigate normally

  /** Fetches `url` as a fragment and splits it into cards and sentinel (or null). */
  async function fetchPage(url, signal) {
    const u = new URL(url, location.href);
    u.searchParams.set("partial", "1");
    const res = await fetch(u, { signal, headers: { Accept: "text/html" } });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    // Same-origin server output, already escaped by maud; a <template> parses
    // it inert, so nothing runs or loads until it is in the document.
    const tpl = document.createElement("template");
    tpl.innerHTML = await res.text();
    const next = tpl.content.querySelector(sentinelSelector);
    next?.remove();
    return { cards: tpl.content, next };
  }

  /** Starts a request, aborting any in flight; returns its id and signal. */
  function begin() {
    inflight?.abort();
    inflight = new AbortController();
    container.setAttribute("aria-busy", "true");
    return { id: ++seq, signal: inflight.signal };
  }

  function end(id) {
    if (id !== seq) return; // a newer request owns the state
    inflight = null;
    container.removeAttribute("aria-busy");
  }

  /** Swaps the current sentinel for `next` (placed after the list), or drops it. */
  function setSentinel(next) {
    if (sentinel) {
      io.unobserve(sentinel);
      sentinel.remove();
    }
    sentinel = next;
    if (next) {
      container.after(next);
      // Observing fires once straight away with the current state, so if
      // the new sentinel is still within the margin the next page loads too.
      io.observe(next);
    }
  }

  async function loadMore() {
    if (inflight || !sentinel) return;
    failed = false;
    const { id, signal } = begin();
    try {
      const { cards, next } = await fetchPage(sentinel.getAttribute("href"), signal);
      if (id !== seq) return;
      container.append(cards);
      setSentinel(next);
    } catch (err) {
      if (id !== seq) return; // aborted by replace()
      // Leave the sentinel as a working link and keep observing it: the
      // observer only fires again once it leaves the margin and comes back,
      // so a retry waits for the user to scroll rather than looping.
      console.warn("infinite scroll:", err);
      failed = true;
    } finally {
      end(id);
    }
  }

  /**
   * Replaces the whole list with the first page of `url`.
   * @returns {Promise<"applied" | "stale" | "failed">}
   */
  async function replace(url) {
    const { id, signal } = begin();
    try {
      const { cards, next } = await fetchPage(url, signal);
      if (id !== seq) return "stale";
      failed = false;
      container.replaceChildren(cards);
      setSentinel(next);
      return "applied";
    } catch {
      return id === seq ? "failed" : "stale";
    } finally {
      end(id);
    }
  }

  const io = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        if (e.isIntersecting && e.target === sentinel) loadMore();
      }
    },
    { rootMargin: "1500px" },
  );
  if (sentinel) io.observe(sentinel);

  // A click loads in place through the same single-flight loader, unless the
  // last attempt failed (then the link navigates as usual) or the user wants
  // a new tab or window.
  const onClick = (e) => {
    const link = e.target instanceof Element && e.target.closest(sentinelSelector);
    if (!link || link !== sentinel || failed) return;
    if (e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    loadMore();
  };
  document.addEventListener("click", onClick);

  return {
    replace,
    /** Stops observing and aborts a pending request. */
    stop() {
      io.disconnect();
      document.removeEventListener("click", onClick);
      seq++;
      inflight?.abort();
    },
  };
}
