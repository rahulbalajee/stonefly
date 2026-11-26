/**
 * Everything a live region is heard to say: each time new words are put in it, as a new node
 * or as new text in the node it has. Counting these, rather than reading the region's text at
 * the end, is what tells one announcement from two, and a repeat from silence.
 */
export function listen(region: HTMLElement): string[] {
  const heard: string[] = [];
  const observer = new MutationObserver((records) => {
    for (const record of records) {
      if (record.type === "characterData") {
        const text = record.target.textContent?.trim();
        if (text) heard.push(text);
      }
      for (const node of record.addedNodes) {
        const text = node.textContent?.trim();
        if (text) heard.push(text);
      }
    }
  });
  observer.observe(region, { childList: true, subtree: true, characterData: true });
  return heard;
}
