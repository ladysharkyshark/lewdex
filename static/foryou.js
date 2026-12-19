// For you, one kind at a time: infinite scroll over the server's pages.
// Vanilla ES2022, no dependencies. Without JS the "Load more" link pages.

import { infiniteScroll } from "/static/scroll.js";

const grid = document.getElementById("items");
if (grid) infiniteScroll(grid, "a.more[data-next]");
