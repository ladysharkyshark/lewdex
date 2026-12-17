// Video grid thumbnails. Vanilla ES2022, no dependencies.
//
// A video card's `.thumb` carries `data-preview`, an animated WebP whose first
// frame is the static thumbnail (the cover, else a frame from the middle),
// followed by short clips. Browsers autoplay animated images in <img>, so the
// file is decoded with WebCodecs' ImageDecoder instead and drawn on a <canvas>:
// frame 0 as soon as its bytes arrive, the rest only while the card is
// hovered or focused, restarting from frame 0 each time.
//
// The download starts when the card nears the viewport and is streamed into
// the decoder, so the still shows before the whole file is in and hovering
// later needs no second request.
//
// Without ImageDecoder (or if the preview fails) the card falls back to the
// static JPEG from `data-thumb`, with an <img> of the WebP shown only while
// hovered.

const FRAME_US = 83_333; // 12 fps, the server's preview rate; used if a frame has no duration
const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
const supported =
  "ImageDecoder" in globalThis &&
  ImageDecoder.isTypeSupported("image/webp").catch(() => false);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

class Preview {
  constructor(thumb) {
    this.thumb = thumb;
    this.decoder = null; // ImageDecoder once frame 0 is shown
    this.ctx = null; // 2D context of the canvas showing the preview
    this.poster = null; // ImageBitmap of frame 0, redrawn when playback stops
    this.fallback = false;
    this.run = 0; // bumped on every start/stop; a stale play loop sees it and exits
    this.hoverImg = null;
  }

  /** Adds `el` above the placeholder but under the VIDEO badge. */
  mount(el) {
    this.thumb.insertBefore(el, this.thumb.querySelector(".badge"));
  }

  async load() {
    if (!(await supported)) return this.useFallback();
    try {
      const res = await fetch(this.thumb.dataset.preview);
      if (!res.ok || !res.body) throw new Error(`preview: HTTP ${res.status}`);
      this.decoder = new ImageDecoder({ data: res.body, type: "image/webp" });
      const { image } = await this.decoder.decode({ frameIndex: 0 });
      this.poster = await createImageBitmap(image);
      image.close();
      const canvas = document.createElement("canvas");
      canvas.width = this.poster.width;
      canvas.height = this.poster.height;
      this.ctx = canvas.getContext("2d");
      this.ctx.drawImage(this.poster, 0, 0);
      this.mount(canvas);
    } catch {
      this.decoder?.close();
      this.decoder = null;
      this.useFallback();
    }
  }

  useFallback() {
    this.fallback = true;
    const img = document.createElement("img");
    img.alt = "";
    img.src = this.thumb.dataset.thumb;
    this.mount(img);
  }

  async start() {
    if (reducedMotion.matches) return;
    const run = ++this.run;
    if (this.fallback) return this.startImg();
    const decoder = this.decoder;
    if (decoder === null) return; // frame 0 not shown yet
    await decoder.completed; // whole file in, so frameCount is final
    if (run !== this.run) return;
    const frames = decoder.tracks.selectedTrack.frameCount;

    let due = performance.now();
    for (let i = 0; run === this.run; i = (i + 1) % frames) {
      let image;
      try {
        ({ image } = await decoder.decode({ frameIndex: i }));
      } catch {
        return; // corrupt frame: keep showing what is there
      }
      if (run !== this.run) {
        image.close();
        return;
      }
      this.ctx.drawImage(image, 0, 0);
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
    this.run++;
    this.hoverImg?.remove();
    this.hoverImg = null;
    if (this.poster) this.ctx.drawImage(this.poster, 0, 0);
  }
}

const previews = new Map();
const io = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      if (!e.isIntersecting) continue;
      io.unobserve(e.target);
      previews.get(e.target).load();
    }
  },
  { rootMargin: "300px" },
);

/**
 * Sets up previews for the video cards under `root` that don't have one yet.
 * Runs once for the page; `scroll.js` calls it for cards it appends.
 */
export function attachPreviews(root = document) {
  for (const thumb of root.querySelectorAll(".thumb[data-preview]")) {
    if (previews.has(thumb)) continue;
    const p = new Preview(thumb);
    previews.set(thumb, p);
    io.observe(thumb);
    const card = thumb.closest(".card") ?? thumb;
    card.addEventListener("pointerenter", () => p.start());
    card.addEventListener("pointerleave", () => p.stop());
    card.addEventListener("focus", () => p.start());
    card.addEventListener("blur", () => p.stop());
  }
}

attachPreviews();
