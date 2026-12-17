// Hover playback for animated video previews. Vanilla ES2022, no dependencies.
//
// Video cards carry `data-preview` pointing at /preview/<path>, an animated
// WebP whose first frame is a poster. Browsers autoplay animated images in
// <img>, so instead the file is decoded with WebCodecs' ImageDecoder and drawn
// on a <canvas> over the static thumbnail: it plays from the start on every
// hover or keyboard focus and stops when the pointer or focus leaves. Nothing
// is fetched until a card is first hovered. Browsers without ImageDecoder get
// an <img> that exists only while hovered.
//
// /preview answers 404 while the server is still generating the file; the
// card then keeps its static thumbnail and asks again on a later hover.

const RETRY_MS = 10_000;
const DEFAULT_FRAME_US = 83_333; // 12 fps, the server's preview rate

const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Per-thumbnail playback state. */
class Preview {
  constructor(thumb) {
    this.thumb = thumb;
    this.url = thumb.dataset.preview;
    this.decoder = null; // Promise<ImageDecoder | null>
    this.failedAt = -Infinity;
    this.run = 0; // bumped on every start/stop; stale loops see it and exit
    this.el = null; // the <canvas> or fallback <img>
  }

  /** Puts `el` over the static image but under the VIDEO badge. */
  mount(el) {
    el.className = "preview";
    el.hidden = true;
    this.thumb.insertBefore(el, this.thumb.querySelector(".badge"));
    this.el = el;
  }

  async load() {
    const res = await fetch(this.url);
    if (!res.ok) return null;
    const decoder = new ImageDecoder({ data: await res.arrayBuffer(), type: "image/webp" });
    await decoder.tracks.ready;
    if (!decoder.tracks.selectedTrack?.animated) {
      decoder.close();
      return null;
    }
    return decoder;
  }

  getDecoder() {
    if (this.decoder === null && performance.now() - this.failedAt >= RETRY_MS) {
      this.decoder = this.load().catch(() => null).then((d) => {
        if (d === null) {
          this.decoder = null;
          this.failedAt = performance.now();
        }
        return d;
      });
    }
    return this.decoder ?? Promise.resolve(null);
  }

  async start() {
    if (reducedMotion.matches) return;
    const run = ++this.run;
    if (!("ImageDecoder" in globalThis)) return this.startImg();

    const decoder = await this.getDecoder();
    if (decoder === null || run !== this.run) return;
    if (this.el === null) this.mount(document.createElement("canvas"));
    const canvas = this.el;
    const ctx = canvas.getContext("2d");
    const frames = decoder.tracks.selectedTrack.frameCount;

    let due = performance.now();
    for (let i = 0; run === this.run; i = (i + 1) % frames) {
      let image;
      try {
        ({ image } = await decoder.decode({ frameIndex: i }));
      } catch {
        break; // corrupt frame: leave the static thumbnail showing
      }
      if (run !== this.run) {
        image.close();
        break;
      }
      if (canvas.width !== image.displayWidth) canvas.width = image.displayWidth;
      if (canvas.height !== image.displayHeight) canvas.height = image.displayHeight;
      ctx.drawImage(image, 0, 0);
      canvas.hidden = false;
      due += (image.duration ?? DEFAULT_FRAME_US) / 1000;
      image.close();
      await sleep(Math.max(0, due - performance.now()));
    }
  }

  /** Fallback: the browser animates the <img> itself while it is shown. */
  startImg() {
    this.el?.remove();
    const img = document.createElement("img");
    img.alt = "";
    img.addEventListener("load", () => {
      if (img === this.el) img.hidden = false;
    });
    img.addEventListener("error", () => {
      if (img === this.el) this.stop();
    });
    this.mount(img);
    img.src = this.url;
  }

  stop() {
    this.run++;
    if (this.el === null) return;
    if (this.el instanceof HTMLImageElement) {
      this.el.remove(); // a fresh <img> next time restarts the animation
      this.el = null;
    } else {
      this.el.hidden = true;
    }
  }
}

for (const thumb of document.querySelectorAll(".thumb[data-preview]")) {
  const p = new Preview(thumb);
  const card = thumb.closest(".card") ?? thumb;
  card.addEventListener("pointerenter", () => p.start());
  card.addEventListener("pointerleave", () => p.stop());
  card.addEventListener("focus", () => p.start());
  card.addEventListener("blur", () => p.stop());
}
