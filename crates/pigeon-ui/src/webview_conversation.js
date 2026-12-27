// Unfolds a conversation. Each message moves into a shadow tree with an html and a body element of
// its own, so its style sheet finds the elements it was written for and none of another message.
(function () {
  const defaults = document.getElementById("gpui-defaults");

  function elementFrom(mark, tag) {
    const element = document.createElement(tag);
    for (const attribute of [...mark.attributes]) element.setAttributeNode(attribute.cloneNode());
    mark.remove();
    return element;
  }

  // WebKit takes the link color of any body for the whole page.
  function keepLinkColor(letter, body) {
    const link = body.getAttribute("link");
    if (link && CSS.supports("color", link)) letter.style.setProperty("--gpui-link", link);
    for (const name of ["link", "alink", "vlink"]) body.removeAttribute(name);
  }

  for (const source of document.querySelectorAll(".gpui-letter > template")) {
    const [htmlMark, bodyMark] = source.content.children;
    const letter = elementFrom(htmlMark, "html");
    const body = elementFrom(bodyMark, "body");
    keepLinkColor(letter, body);
    body.append(source.content);
    letter.append(body);
    source.parentElement.attachShadow({ mode: "open" }).append(defaults.cloneNode(true), letter);
    source.remove();
  }
})();
