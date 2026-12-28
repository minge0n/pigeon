// Reads what is selected on the page. A selection ends at the border of a shadow tree for most of
// the APIs of a browser, and in a dark theme the text has colors that nobody wants to paste.
(function () {
  if (!document.getElementById("gpui-canvas")) return;

  const hosts = [...document.querySelectorAll(".gpui-letter")].filter((host) => host.shadowRoot);
  const KEPT = new Set(["href", "alt", "colspan", "rowspan", "start", "type"]);

  function composedRange(selection) {
    const shadowRoots = hosts.map((host) => host.shadowRoot);
    try {
      return selection.getComposedRanges({ shadowRoots })[0];
    } catch {
      // Safari 17 takes the roots one by one.
      return selection.getComposedRanges(...shadowRoots)[0];
    }
  }

  function rangeOver(node) {
    const range = document.createRange();
    range.selectNodeContents(node);
    return range;
  }

  const hostOf = (node) => hosts.find((host) => host.shadowRoot === node.getRootNode());

  // One range for each tree that the selection reaches, from top to bottom.
  function rangesOf({ startContainer, startOffset, endContainer, endOffset }) {
    const [first, last] = [hostOf(startContainer), hostOf(endContainer)];
    const around = document.createRange();
    if (first) around.setStartBefore(first);
    else around.setStart(startContainer, startOffset);
    if (last) around.setEndAfter(last);
    else around.setEnd(endContainer, endOffset);

    const parts = [...document.querySelectorAll(".gpui-heading, .gpui-letter")];
    return parts.filter((part) => around.intersectsNode(part)).map((part) => {
      const range = rangeOver(part.shadowRoot?.querySelector("body") ?? part);
      const holds = (node) => (part === hostOf(node)) || (!part.shadowRoot && part.contains(node));
      if (holds(startContainer)) range.setStart(startContainer, startOffset);
      if (holds(endContainer)) range.setEnd(endContainer, endOffset);
      return range;
    });
  }

  // A clone lacks the elements around the selection, and only they tell what is folded away.
  function contentsOf(range) {
    let contents = range.cloneContents();
    const within = range.commonAncestorContainer;
    let around = within.nodeType === Node.ELEMENT_NODE ? within : within.parentElement;
    while (around?.closest("details")) {
      const wrapper = around.cloneNode(false);
      wrapper.append(contents);
      contents = wrapper;
      around = around.parentElement;
    }
    return contents;
  }

  // Text is read the way it is laid out, so a copy of it has to be in the page for a moment.
  function textOf(range) {
    const within = range.commonAncestorContainer;
    const parent = within.nodeType === Node.ELEMENT_NODE ? within : within.parentElement;
    const copy = document.createElement("gpui-copy");
    copy.style.cssText = `all:initial;display:block;position:absolute;left:-99999px;
      width:${innerWidth}px;white-space:${getComputedStyle(parent).whiteSpace}`;
    copy.append(contentsOf(range));
    const tree = range.startContainer.getRootNode();
    (tree.querySelector("body") ?? document.body).append(copy);
    const text = copy.innerText;
    copy.remove();
    return text.trim();
  }

  function markupOf(range) {
    const copy = document.createElement("div");
    copy.append(contentsOf(range));
    // What is folded away was not on the screen, so whoever copies does not know that it is there.
    for (const folded of copy.querySelectorAll("details:not([open])")) {
      folded.replaceChildren(folded.querySelector(":scope > summary") ?? "");
    }
    const unseen = "style, img, template, .gpui-envelope[open] > summary";
    for (const element of copy.querySelectorAll(unseen)) element.remove();
    // `open` is not kept, so the details would be folded away again where they are pasted.
    for (const details of copy.querySelectorAll("details")) {
      const block = document.createElement("div");
      block.append(...details.childNodes);
      details.replaceWith(block);
    }
    for (const element of copy.querySelectorAll("*")) {
      for (const { name } of [...element.attributes]) {
        if (!KEPT.has(name)) element.removeAttribute(name);
      }
    }
    return copy.innerHTML;
  }

  function read() {
    const selection = getSelection();
    if (hosts.length === 0) {
      if (selection.isCollapsed) return null;
      const ranges = Array.from({ length: selection.rangeCount }, (_, i) => selection.getRangeAt(i));
      return { text: selection.toString(), html: ranges.map(markupOf).join("") };
    }
    const composed = composedRange(selection);
    if (!composed || composed.collapsed) return null;
    const ranges = rangesOf(composed);
    const texts = ranges.map(textOf).filter((text) => text !== "");
    return { text: texts.join("\n\n"), html: ranges.map(markupOf).join("") };
  }

  // The bridge world keeps these out of reach of the message.
  window.gpuiSelection = () => {
    const selected = read();
    return selected && selected.text !== "" ? JSON.stringify(selected) : "";
  };
  window.gpuiSelectAll = () => getSelection().selectAllChildren(document.body);

  document.addEventListener("copy", (event) => {
    const selected = read();
    if (!selected || selected.text === "") return;
    event.clipboardData.setData("text/plain", selected.text);
    event.clipboardData.setData("text/html", selected.html);
    event.preventDefault();
  });
})();
