// Video grid thumbnails. Vanilla ES2022, no dependencies.
//
// A video card's `.thumb` carries `data-thumb`, the still (the cover, else a
// frame from the middle), and `data-preview`, an animated WebP of short
// clips. The still is shown at once: it is one frame, quick to make, so a
// card never waits on its preview. The preview is downloaded meanwhile and,
// once it is in, played over the still while the card is hovered or
// focused, restarting from its first frame each time.
//
// Browsers autoplay animated images in <img>, so the preview is decoded
// with WebCodecs' ImageDecoder instead and drawn on a <canvas>, shown only
// while playing. The download starts when the card nears the viewport and
// is streamed into the decoder, so hovering later needs no second request;
// a card hovered before its preview is in starts playing when it arrives.
// Once a card is far off-screen again its decoder and elements are
// released, and it loads afresh on return.
//
// Without ImageDecoder (or if the preview fails) an <img> of the WebP is
// shown over the still while hovered.
//
// Touch screens have no hover: a finger only "hovers" while it is held down.
// So where the main pointer can't hover (`hover: none`), the card nearest
// the middle of the screen plays instead, one at a time, as the page
// scrolls, and pointer and focus are ignored. A tap still just opens the
// card. Nothing plays there with data saver on, and nowhere under reduced
// motion; in both cases the preview isn't downloaded either.
//
// Cards may be added or removed later (infinite scroll, re-sorting): a
// MutationObserver picks new ones up and forgets removed ones, and hover and
// focus are handled by delegation on the document, so nothing is bound per
// card.

const FRAME_US = 83_333; // 12 fps, the server's preview rate; used if a frame has no duration
const SELECTOR = ".thumb[data-preview]";
const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
const noHover = matchMedia("(hover: none)");
const saveData = navigator.connection?.saveData === true;
// Whether a preview could ever play on this device, so is worth downloading.
const playable = () => !reducedMotion.matches && !(noHover.matches && saveData);
const supported =
  "ImageDecoder" in globalThis &&
  ImageDecoder.isTypeSupported("image/webp").catch(() => false);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

class Preview {
  constructor(thumb) {
    this.thumb = thumb;
    this.active = false; // load() has been called since the last release
    this.gen = 0; // bumped on release; a load() that sees it changed backs out
    this.abort = null; // AbortController of the preview download
    this.still = null; // the <img> of the still
    this.canvas = null; // the <canvas> the preview plays on, once it is in
    this.decoder = null; // ImageDecoder of the preview, once it is in
    this.ctx = null; // 2D context of `canvas`
    this.fallback = false;
    this.hovered = false; // between start() and stop()
    this.run = 0; // bumped on every start/stop; a stale play loop sees it and exits
    this.hoverImg = null;
  }

  /** Adds `el` above the placeholder but under the VIDEO badge. */
  mount(el) {
    this.thumb.insertBefore(el, this.thumb.querySelector(".kind-badge"));
  }

  async load() {
    this.active = true;
    const gen = this.gen;
    const still = document.createElement("img");
    still.alt = "";
    // A failed still leaves the striped placeholder, as for photos.
    still.addEventListener("error", () => still.remove());
    still.src = this.thumb.dataset.thumb;
    this.still = still;
    this.mount(still);

    if (!playable()) return;
    if (!(await supported)) return this.useFallback(gen);
    const abort = (this.abort = new AbortController());
    let decoder = null;
    try {
      const res = await fetch(this.thumb.dataset.preview, { signal: abort.signal });
      if (!res.ok || !res.body) throw new Error(`preview: HTTP ${res.status}`);
      decoder = new ImageDecoder({ data: res.body, type: "image/webp" });
      await decoder.completed; // whole file in, so frameCount is final
      if (gen !== this.gen) throw new Error("preview: released");
      const { width, height } = await decoder.decode({ frameIndex: 0 }).then(({ image }) => {
        const size = { width: image.displayWidth, height: image.displayHeight };
        image.close();
        return size;
      });
      if (gen !== this.gen) throw new Error("preview: released");
      const canvas = document.createElement("canvas");
      canvas.width = width;
      canvas.height = height;
      canvas.hidden = true;
      this.ctx = canvas.getContext("2d");
      this.decoder = decoder;
      this.canvas = canvas;
      this.mount(canvas);
      if (this.hovered) this.start();
    } catch {
      // Whatever this attempt made is ours to close; nothing was committed.
      decoder?.close();
      if (gen === this.gen) this.useFallback(gen);
    }
  }

  useFallback(gen) {
    if (gen !== this.gen) return; // released while waiting on `supported`
    this.fallback = true;
    if (this.hovered) this.start();
  }

  async start() {
    this.hovered = true;
    if (!playable()) return;
    const run = ++this.run;
    if (this.fallback) return this.startImg();
    const { decoder, ctx, canvas } = this;
    if (decoder === null) return; // not in yet: load() starts it on arrival
    const frames = decoder.tracks.selectedTrack.frameCount;

    let due = performance.now();
    for (let i = 0; run === this.run; i = (i + 1) % frames) {
      let image;
      try {
        ({ image } = await decoder.decode({ frameIndex: i }));
      } catch {
        return; // corrupt frame or closed decoder: keep showing what is there
      }
      if (run !== this.run) {
        image.close();
        return;
      }
      ctx.drawImage(image, 0, 0);
      canvas.hidden = false;
      due += (image.duration || FRAME_US) / 1000;
      image.close();
      await sleep(Math.max(0, due - performance.now()));
    }
  }

  /** The browser animates this <img> itself; a fresh one restarts it. */
  startImg() {
    this.hoverImg?.remove();
    const img = document.createElement("img");
    img.alt = "";
    img.hidden = true;
    img.addEventListener("load", () => (img.hidden = false));
    img.addEventListener("error", () => img.remove());
    img.src = this.thumb.dataset.preview;
    this.mount(img);
    this.hoverImg = img;
  }

  stop() {
    this.hovered = false;
    this.run++;
    this.hoverImg?.remove();
    this.hoverImg = null;
    if (this.canvas) this.canvas.hidden = true; // back to the still
  }

  /**
   * Drops everything load() and start() made, back to the state of a fresh
   * Preview. A play loop sees `run` change (or its decode reject) and exits
   * without drawing; a load() still in flight sees `gen` change and closes
   * what it made instead of mounting it.
   */
  release() {
    this.run++;
    this.gen++;
    this.abort?.abort();
    this.decoder?.close();
    this.still?.remove();
    this.canvas?.remove();
    this.hoverImg?.remove();
    this.active = false;
    this.abort = this.still = this.canvas = this.decoder = this.ctx = this.hoverImg = null;
    this.fallback = false;
  }
}

const previews = new Map();

// Starts the download when a card comes within 300px of the viewport.
const near = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      if (!e.isIntersecting) continue;
      near.unobserve(e.target);
      previews.get(e.target)?.load();
    }
  },
  { rootMargin: "300px" },
);

// Releases a loaded card once it is far off-screen, and re-arms `near` so it
// loads again when scrolled back.
const far = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      const p = previews.get(e.target);
      if (e.isIntersecting || !p?.active) continue;
      p.release();
      near.observe(e.target);
    }
  },
  { rootMargin: "3000px 0px" },
);

// Without hover: the thumbs crossing the middle fifth of the viewport. Of
// those, the one whose centre is nearest the viewport's plays; it stops once
// it leaves the band, or another is nearer.
const inBand = new Set();
let centred = null;

const band = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      if (e.isIntersecting) inBand.add(e.target);
      else inBand.delete(e.target);
    }
    pickCentre();
  },
  { rootMargin: "-40% 0px -40% 0px" },
);

function pickCentre() {
  let best = null;
  if (noHover.matches) {
    const cx = innerWidth / 2;
    const cy = innerHeight / 2;
    let bestDist = Infinity;
    for (const thumb of inBand) {
      const r = thumb.getBoundingClientRect();
      const dist = Math.hypot(r.x + r.width / 2 - cx, r.y + r.height / 2 - cy);
      if (dist < bestDist) [best, bestDist] = [thumb, dist];
    }
  }
  if (best === centred) return;
  previews.get(centred)?.stop();
  centred = best;
  previews.get(centred)?.start();
}

// Two rows can sit in the band at once, and which is nearer changes as the
// page scrolls without either crossing the band's edge.
let pickQueued = false;
addEventListener(
  "scroll",
  () => {
    if (pickQueued || inBand.size < 2) return;
    pickQueued = true;
    requestAnimationFrame(() => {
      pickQueued = false;
      pickCentre();
    });
  },
  { passive: true },
);

// A tablet that gains or loses a mouse switches between the two modes.
noHover.addEventListener("change", () => {
  for (const p of previews.values()) if (p.hovered) p.stop();
  centred = null;
  pickCentre();
});

function track(thumb) {
  if (previews.has(thumb)) return;
  previews.set(thumb, new Preview(thumb));
  near.observe(thumb);
  far.observe(thumb);
  band.observe(thumb);
}

function forget(thumb) {
  previews.get(thumb)?.release();
  previews.delete(thumb);
  near.unobserve(thumb);
  far.unobserve(thumb);
  band.unobserve(thumb);
  inBand.delete(thumb);
  if (thumb === centred) centred = null;
}

for (const thumb of document.querySelectorAll(SELECTOR)) track(thumb);

new MutationObserver((records) => {
  let removed = false;
  for (const r of records) {
    removed ||= r.removedNodes.length > 0;
    for (const node of r.addedNodes) {
      if (!(node instanceof Element)) continue;
      if (node.matches(SELECTOR)) track(node);
      for (const thumb of node.querySelectorAll(SELECTOR)) track(thumb);
    }
  }
  // Checking connectedness rather than the removed nodes themselves means a
  // card that was merely moved keeps its preview.
  if (removed) {
    for (const thumb of previews.keys()) if (!thumb.isConnected) forget(thumb);
  }
}).observe(document.body, { childList: true, subtree: true });

/** The hover/focus host for `target` (its card, else a bare thumb) and its Preview. */
function lookup(target) {
  if (!(target instanceof Element)) return null;
  const host = target.closest(".card") ?? target.closest(SELECTOR);
  if (!host) return null;
  const thumb = host.matches(SELECTOR) ? host : host.querySelector(SELECTOR);
  const preview = thumb && previews.get(thumb);
  return preview ? { host, preview } : null;
}

// Moving between a card's own descendants fires over/out pairs; only a move
// across the card's edge (relatedTarget outside it) counts as enter/leave.
function delegate(type, action) {
  document.addEventListener(type, (e) => {
    if (noHover.matches) return; // the centre card plays instead
    const hit = lookup(e.target);
    if (!hit) return;
    if (e.relatedTarget instanceof Node && hit.host.contains(e.relatedTarget)) return;
    hit.preview[action]();
  });
}

delegate("pointerover", "start");
delegate("pointerout", "stop");
delegate("focusin", "start");
delegate("focusout", "stop");

/**
 * Starts tracking the video cards under `root`. Cards added to the page are
 * picked up anyway; this is for callers that want it to happen at once.
 */
export function attachPreviews(root = document) {
  for (const thumb of root.querySelectorAll(SELECTOR)) track(thumb);
}

// Back shows a listing as it was before the video was played, so its card
// has the wrong mark, or none. userdata.js notes in sessionStorage what this
// tab has started and watched since; the marks are the ones
// views::card_marked renders. A watched video stays watched.
const MARKS = {
  started: { label: "In progress", icon: "clock_loader_40" },
  watched: { label: "Watched", icon: "check" },
};
addEventListener("pageshow", (e) => {
  const back = performance.getEntriesByType("navigation")[0]?.type === "back_forward";
  if (!e.persisted && !back) return;
  const seen = JSON.parse(sessionStorage.getItem("watched") ?? "{}");
  for (const thumb of document.querySelectorAll(SELECTOR)) {
    const state = seen[decodeURIComponent(thumb.dataset.preview.slice("/preview/".length))];
    if (!state || thumb.querySelector(".watched-mark")) continue;
    thumb.querySelector(".started-mark")?.remove();
    const mark = document.createElement("span");
    mark.className = `${state}-mark`;
    mark.role = "img";
    mark.ariaLabel = mark.title = MARKS[state].label;
    mark.innerHTML = `<i aria-hidden="true">${MARKS[state].icon}</i>`;
    thumb.append(mark);
  }
});
