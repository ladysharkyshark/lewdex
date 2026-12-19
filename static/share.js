// "Copy link" on the share page: copies the signed link as a full URL.
for (const button of document.querySelectorAll("button[data-copy]")) {
  if (!navigator.clipboard) continue;
  button.hidden = false;
  button.addEventListener("click", async () => {
    const url = new URL(button.dataset.copy, location.href).href;
    const label = button.querySelector("span") ?? button;
    try {
      await navigator.clipboard.writeText(url);
      label.textContent = "Copied";
    } catch {
      label.textContent = "Couldn't copy: use the link above";
    }
  });
}
