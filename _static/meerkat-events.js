/* Count by kind what readers take from a manual. No search word and no text of a page is sent. */
document.addEventListener("click", (event) => {
  const link = event.target.closest("a, button");
  if (!link || typeof window.antics?.event !== "function") return;
  if (link.closest(".ookcite-card, .ookcite-widget, .ookcite-bib-block")) {
    if (link.matches("[download], [data-ook-export]")) {
      window.antics.event("Export references");
    } else if (link.matches("[data-ook-copy-text], [data-ook-copy-bib], [data-ook-copy-apa]")) {
      window.antics.event("Copy reference");
    }
  } else if (link.pathname?.endsWith(".pdf")) {
    window.antics.event("Open PDF");
  } else if (link.closest("figure") && link.querySelector("img")) {
    window.antics.event("Inspect figure");
  }
}, { capture: true });
