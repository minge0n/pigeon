// Draws a message that was designed for white paper on a dark page. Only colors change, each one
// for a color of the same role, so photos, brand colors and the layout stay as they were sent. A
// picture that is nothing but dark ink is drawn in light ink, as text is.
(function () {
  const root = document.documentElement;
  const canvas = document.getElementById("gpui-canvas");
  if (!canvas) return;

  const WHITE = [255, 255, 255];
  const READABLE = 4.5;
  const VISIBLE = 3;
  const SIDES = ["top", "right", "bottom", "left"];
  const PICTURES = new Set(["IMG", "PICTURE", "SOURCE", "VIDEO", "CANVAS"]);
  // Black turns into a gray as light as the text of Pigeon, and a slight cast keeps its hue.
  const LIGHT_INK = "invert(0.92) hue-rotate(180deg)";

  let surfaces, text, muted, hairline, link, darkLink;

  function readPalette() {
    const variables = getComputedStyle(root);
    const named = (name) => {
      const hex = variables.getPropertyValue("--gpui-" + name).trim();
      return [1, 3, 5].map((start) => parseInt(hex.slice(start, start + 2), 16));
    };
    surfaces = [named("bg"), named("container"), named("card")];
    [text, muted, hairline] = [named("text"), named("muted"), named("hairline")];
    [link, darkLink] = [named("link"), named("dark-link")];
  }

  // Colors are [red, green, blue] from 0 to 255, and [hue, saturation, lightness] from 0 to 1.

  function parsed(css) {
    const parts = /^rgba?\(([^)]*)\)$/.exec(css);
    if (!parts) return null;
    const [red, green, blue, alpha = 1] = parts[1].split(/[\s,/]+/).map(Number);
    return { rgb: [red, green, blue], alpha };
  }

  const mixed = (from, to, share) => from.map((part, i) => part + (to[i] - part) * share);
  const over = (color, below) => mixed(below, color.rgb, color.alpha);
  const isSame = (a, b) => a.every((part, i) => Math.abs(part - b[i]) <= 2);

  function luminance(rgb) {
    const [red, green, blue] = rgb.map((part) => {
      const share = part / 255;
      return share <= 0.04045 ? share / 12.92 : ((share + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * red + 0.7152 * green + 0.0722 * blue;
  }

  function contrast(a, b) {
    const [light, dark] = [luminance(a), luminance(b)].sort((x, y) => y - x);
    return (light + 0.05) / (dark + 0.05);
  }

  const chroma = (rgb) => (Math.max(...rgb) - Math.min(...rgb)) / 255;
  const lightness = (rgb) => (Math.max(...rgb) + Math.min(...rgb)) / 510;

  function toHsl(rgb) {
    const [red, green, blue] = rgb;
    const range = Math.max(...rgb) - Math.min(...rgb);
    const light = lightness(rgb);
    if (range === 0) return [0, 0, light];
    const saturation = range / 255 / (1 - Math.abs(2 * light - 1));
    const top = Math.max(...rgb);
    let sixth = (red - green) / range + 4;
    if (top === red) sixth = ((green - blue) / range + 6) % 6;
    else if (top === green) sixth = (blue - red) / range + 2;
    return [sixth / 6, saturation, light];
  }

  function toRgb([hue, saturation, light]) {
    const reach = saturation * Math.min(light, 1 - light);
    return [0, 8, 4].map((offset) => {
      const step = (offset + hue * 12) % 12;
      return 255 * (light - reach * Math.max(-1, Math.min(step - 3, 9 - step, 1)));
    });
  }

  // Close to white even a faint tint has a high saturation, and close to white or black a slight
  // cast still reads as gray, so neither number decides alone.
  const isTinted = (rgb) => chroma(rgb) >= 0.035 && toHsl(rgb)[1] >= 0.45;
  const isGrayInk = (rgb) =>
    chroma(rgb) <= 0.12 ||
    toHsl(rgb)[1] <= 0.25 ||
    (chroma(rgb) <= 0.25 && luminance(rgb) < 0.03);

  // The same hue, only as much lighter as it takes to stand out from `surface`.
  function lifted(rgb, surface, ratio) {
    if (contrast(rgb, surface) >= ratio) return rgb;
    const [hue, saturation, light] = toHsl(rgb);
    let [low, high] = [light, 1];
    for (let step = 0; step < 8; step += 1) {
      const middle = (low + high) / 2;
      if (contrast(toRgb([hue, saturation, middle]), surface) < ratio) low = middle;
      else high = middle;
    }
    return toRgb([hue, saturation, high]);
  }

  // Black turns into the text color of Pigeon, and grays keep their order of importance.
  function ink(rgb, surface, ratio) {
    if (isSame(rgb, link)) return lifted(darkLink, surface, ratio);
    if (!isGrayInk(rgb)) return lifted(rgb, surface, ratio);
    const [strong, soft, faint] = [0.2, 1 / 3, 0.6];
    const light = lightness(rgb);
    let gray = rgb;
    if (light <= strong) gray = text;
    else if (light <= soft) gray = mixed(text, muted, (light - strong) / (soft - strong));
    else if (light < faint) {
      gray = mixed(muted, Array(3).fill(faint * 255), (light - soft) / (faint - soft));
    }
    return lifted(gray, surface, ratio);
  }

  // As far above a raised surface as it is above the page.
  const hairlineOn = (surface) => hairline.map((part, i) => part + surface[i] - surfaces[0][i]);

  function line(rgb, surface) {
    if (luminance(rgb) <= 0.45) return ink(rgb, surface, VISIBLE);
    if (!isTinted(rgb)) return hairlineOn(surface);
    const [hue, saturation] = toHsl(rgb);
    return toRgb([hue, saturation * 0.45, 0.32]);
  }

  // A surface is what lies behind a text: the color its sender saw (`was`), the color drawn now,
  // and its step on the ramp of dark surfaces. One that `isKept` looks just as it was designed,
  // and so does the text on it.

  function step(rgb, behind) {
    if (!behind || behind.isKept || behind.level === null) return 0;
    const isRaised = luminance(rgb) > luminance(behind.was);
    if (isRaised) return behind.level === 2 ? 1 : 2;
    return behind.level === 1 ? 2 : 1;
  }

  function surface(was, behind) {
    if (behind && !behind.isKept && isSame(was, behind.was)) return behind;
    const light = luminance(was);
    if (light > 0.72 && !isTinted(was)) {
      const level = step(was, behind);
      return { was, now: surfaces[level], level };
    }
    if (light > 0.72 && chroma(was) <= 0.4) {
      const [hue, saturation, height] = toHsl(was);
      const depth = Math.min(0.22, 0.16 + (1 - height) * 0.3);
      return { was, now: toRgb([hue, saturation * 0.4, depth]), level: null };
    }
    return { was, now: was, level: null, isKept: true };
  }

  // Old mail draws its rules as cells that are one pixel high.
  const isRule = (node) => node.isThin && luminance(node.background.rgb) > 0.45;

  const hasPicture = (css, isBlocked) =>
    css !== "none" && !(isBlocked && !/gradient\(|data:|cid:/.test(css));

  // A picture on a color of its own does not need the one of the page.
  function isBare(image) {
    const { filter, backgroundColor, backgroundImage } = getComputedStyle(image);
    const background = parsed(backgroundColor);
    return filter === "none" && backgroundImage === "none" && !(background?.alpha > 0);
  }

  // Everything is read before anything is painted. A color that a parent passes on would
  // otherwise already be the new one, and each change would lay the page out again.
  function read(element, parent, nodes) {
    const style = getComputedStyle(element);
    const isDrawing = element.namespaceURI !== root.namespaceURI;
    const background = parsed(style.backgroundColor);
    // In a conversation every message has an html element, which says whether its images may load.
    const blocksImages =
      element.tagName === "HTML" ? element.dataset.gpuiImages === "blocked" : parent.blocksImages;
    const picture = hasPicture(style.backgroundImage, blocksImages);
    const node = {
      element,
      parent,
      blocksImages,
      picture,
      background: background && background.alpha > 0 ? background : null,
      color: parsed(style.color),
      borders: SIDES.filter((side) => style.getPropertyValue(`border-${side}-style`) !== "none")
        .map((side) => [side, parsed(style.getPropertyValue(`border-${side}-color`))])
        .filter(([, color]) => color && color.alpha > 0),
      isThin:
        Boolean(background && (background.alpha > 0 || picture)) &&
        Math.min(element.offsetHeight, element.offsetWidth) <= 3 &&
        !element.querySelector("img"),
      shapes: null,
      images: [],
    };
    nodes.push(node);
    if (isDrawing) {
      node.shapes = [element, ...element.querySelectorAll("*")].flatMap((shape) =>
        ["fill", "stroke"]
          .filter((property) => getComputedStyle(shape)[property] !== "none")
          .map((property) => [shape, property, parsed(getComputedStyle(shape)[property])]),
      );
      return;
    }
    const children = [...element.children, ...(element.shadowRoot?.children ?? [])];
    for (const child of children) {
      if (!PICTURES.has(child.tagName)) read(child, node, nodes);
      const images = child.tagName === "PICTURE" ? child.querySelectorAll("img") : [child];
      node.images.push(...[...images].filter((it) => it.tagName === "IMG" && isBare(it)));
    }
  }

  const original = new Map();

  function restyle(element, property, value) {
    if (!original.has(element)) original.set(element, element.getAttribute("style"));
    element.style.setProperty(property, value, "important");
  }

  const paint = (element, property, rgb) =>
    restyle(element, property, `rgb(${rgb.map(Math.round).join(", ")})`);

  // The pictures that now have a dark surface behind them, and whether each address is dark ink.
  let onDark = [];
  const inks = new Map();

  function lighten(address) {
    if (!inks.get(address)) return;
    for (const image of onDark) {
      if (image.currentSrc === address) restyle(image, "filter", LIGHT_INK);
    }
  }

  async function examine(image) {
    try {
      if (!image.complete) await image.decode();
      const address = image.currentSrc;
      if (address !== "" && !inks.has(address)) {
        inks.set(address, false);
        inks.set(address, await window.gpuiIsDarkInk(image));
      }
      lighten(address);
    } catch {
      // A picture that cannot be read stays as it was sent.
    }
  }

  function restore() {
    for (const [element, style] of original) {
      if (style === null) element.removeAttribute("style");
      else element.setAttribute("style", style);
    }
    original.clear();
    onDark = [];
  }

  function placed(node, behind) {
    const { element, background, picture, isThin } = node;
    if (picture) {
      // The picture may leave gaps, and dark text on it was meant for the paper behind it.
      const was = background ? over(background, behind.was) : behind.was;
      const isForPaper = node.color && contrast(node.color.rgb, was) >= contrast(node.color.rgb, behind.now);
      if (!background && !behind.isKept && !isThin && isForPaper) {
        paint(element, "background-color", was);
      }
      return { was, now: was, level: null, isKept: true };
    }
    if (!background) return behind;
    if (behind.isKept && background.alpha < 1) return behind;
    const was = over(background, behind.was);
    if (!behind.isKept && isRule(node) && !isTinted(was)) {
      paint(element, "background-color", hairlineOn(behind.now));
      return behind;
    }
    const own = surface(was, behind);
    if (!own.isKept) paint(element, "background-color", own.now);
    return own;
  }

  function adapt() {
    readPalette();
    canvas.disabled = true;

    const nodes = [];
    read(root, null, nodes);
    const [page] = nodes;
    const body = nodes.find((node) => node.element === document.body);
    // The background of a body is that of the whole page, unless html has one too.
    const paper = page.background ?? (page.picture ? null : body?.background);
    const sheet = surface(paper ? over(paper, WHITE) : WHITE, null);
    page.background = null;
    paint(root, "background-color", sheet.now);

    for (const node of nodes) {
      const { element, parent, color, borders, shapes, images } = node;
      node.surface = placed(node, parent ? parent.surface : sheet);
      const { was, now, isKept } = node.surface;

      node.ink = null;
      if (color && color.alpha > 0) {
        const seen = over(color, was);
        node.ink = isKept ? seen : ink(seen, now, READABLE);
        const isPassedOn = parent?.ink && isSame(parent.color.rgb, color.rgb);
        if (!isSame(node.ink, color.rgb) || (isPassedOn && !isSame(parent.ink, node.ink))) {
          paint(element, "color", node.ink);
        }
      }
      if (isKept) continue;
      onDark.push(...images);
      for (const [side, border] of borders) {
        const drawn = over(border, was);
        const isDivider = element.tagName === "HR" && !isTinted(drawn);
        paint(element, `border-${side}-color`, isDivider ? hairlineOn(now) : line(drawn, now));
      }
      // A gradient or a pattern is not a color, and makes the drawing a picture.
      if (shapes?.every(([, , fill]) => fill && lightness(fill.rgb) <= 0.14)) {
        for (const [shape, property] of shapes) paint(shape, property, text);
      }
    }
    root.style.setProperty("color-scheme", "dark", "important");
    for (const address of new Set(onDark.map((image) => image.currentSrc))) lighten(address);
    for (const image of onDark) if (!inks.has(image.currentSrc)) examine(image);
  }

  // The background of a body is that of the whole page, unless html has one too.
  function showPaper() {
    const body = getComputedStyle(document.body);
    canvas.disabled = body.backgroundColor !== "rgba(0, 0, 0, 0)" || body.backgroundImage !== "none";
  }

  function draw() {
    restore();
    if (root.hasAttribute("data-gpui-adapt")) adapt();
    else showPaper();
  }

  // No transition of the sender may play while the colors change.
  function drawInTheme(styles, isAdapted) {
    root.setAttribute("data-gpui-restyling", "");
    document.getElementById("gpui-theme").textContent = styles;
    root.toggleAttribute("data-gpui-adapt", isAdapted);
    draw();
    void document.body.offsetHeight;
    root.removeAttribute("data-gpui-restyling");
  }

  // The bridge world keeps this out of reach of the message.
  window.gpuiShowTheme = (styles, isAdapted) => {
    const change = () => drawInTheme(styles, isAdapted);
    const isSeen = document.visibilityState === "visible";
    const wantsMotion = !matchMedia("(prefers-reduced-motion: reduce)").matches;
    if (isSeen && wantsMotion && document.startViewTransition) document.startViewTransition(change);
    else change();
  };

  try {
    draw();
    // Images change the height of the cells around them, and with it what looks like a rule.
    window.addEventListener("load", draw);
    matchMedia("(prefers-color-scheme: dark)").addEventListener("change", draw);
  } finally {
    root.setAttribute("data-gpui-adapted", "");
  }
})();
