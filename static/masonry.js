// Masonry card grids (#189). Vanilla ES2022, no dependencies. Loaded only
// when the page is rendered with `body.masonry` (views::page_full).
//
// In masonry each card keeps its picture's shape (style.css), so cards
// differ in height. Beer's `.grid` still makes the columns and places the
// cards in reading order; under `.masonry` its rows are 2px tall with no
// gap between them, and this module gives each card a row span as tall as
// the card plus the column gap. A card then starts right below the one
// above it in its column instead of below the tallest card of the row.
//
// A ResizeObserver per card re-spans it whenever its height changes: when
// its picture loads, or the columns get wider or narrower. A span never
// changes a card's own height (it sits at the top of its area), so this
// can't loop. Cards added later (infinite scroll, re-sorting) are picked up
// by a MutationObserver, as in preview.js, and removed ones let go.
//
// A card whose picture's shape the server knows carries it in the thumb's
// `data-shape` ("1920 / 1080"). It becomes the thumb's aspect ratio here
// (the CSP allows no inline styles), so the card has its final height
// before its picture loads and nothing moves while scrolling. Other cards
// take the shape of their still once it loads.
//
// Without JS the grid stays a grid of rows.

const ROW_PX = 2; // `grid-auto-rows` under `.masonry .grid` in style.css
const SELECTOR = ".grid > .card";

const sized = new ResizeObserver((entries) => {
  for (const e of entries) {
    const card = e.target;
    const gap = parseFloat(getComputedStyle(card.parentElement).columnGap) || 0;
    const height = e.borderBoxSize[0].blockSize;
    card.style.gridRowEnd = `span ${Math.ceil((height + gap) / ROW_PX)}`;
  }
});

function track(card) {
  const thumb = card.querySelector(".thumb[data-shape]");
  if (thumb) thumb.style.aspectRatio = thumb.dataset.shape;
  sized.observe(card);
}

for (const card of document.querySelectorAll(SELECTOR)) track(card);

/** Calls `f` on `node` and on every card under it that it is or holds. */
function eachCard(node, f) {
  if (!(node instanceof Element)) return;
  if (node.matches(SELECTOR)) f(node);
  for (const card of node.querySelectorAll(SELECTOR)) f(card);
}

new MutationObserver((records) => {
  for (const r of records) {
    for (const node of r.removedNodes) eachCard(node, (c) => sized.unobserve(c));
    for (const node of r.addedNodes) eachCard(node, track);
  }
}).observe(document.body, { childList: true, subtree: true });
