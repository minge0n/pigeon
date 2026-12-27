// Tells a picture that is nothing but dark ink, such as a black logo on no background, from every
// other one. Ink disappears on a dark page. Anything in doubt counts as another picture.
(function () {
  const MIN_SIDE = 4;
  const MAX_PIXELS = 2048 * 2048;
  const SAMPLES = 64 * 64;
  const CANNOT_BE_TRANSPARENT = /^data:image\/jpe?g|\.jpe?g(?:$|[?#&%])/i;

  const CLEAR = 32;
  const SOLID = 200;
  const MAX_CHROMA = 24;
  const DARK = 0.22;
  const BRIGHT = 0.7;
  const LEVELS = 16;
  const FLAT_LEVELS = 3;

  function luminance(red, green, blue) {
    const [r, g, b] = [red, green, blue].map((part) => {
      const share = part / 255;
      return share <= 0.04045 ? share / 12.92 : ((share + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  }

  // Single pixels, not averages of them: those would blur thin letters into their background.
  function sampled(picture) {
    const { naturalWidth, naturalHeight } = picture;
    const scale = Math.min(1, Math.sqrt(SAMPLES / (naturalWidth * naturalHeight)));
    const width = Math.max(1, Math.round(naturalWidth * scale));
    const height = Math.max(1, Math.round(naturalHeight * scale));
    const canvas = document.createElement("canvas");
    [canvas.width, canvas.height] = [width, height];
    const context = canvas.getContext("2d", { willReadFrequently: true });
    context.imageSmoothingEnabled = false;
    context.drawImage(picture, 0, 0, width, height);
    return { width, height, data: context.getImageData(0, 0, width, height).data };
  }

  function hasClearBackground({ width, height, data }) {
    let [clear, edge, clearEdge] = [0, 0, 0];
    for (let y = 0; y < height; y += 1) {
      for (let x = 0; x < width; x += 1) {
        const isClear = data[(y * width + x) * 4 + 3] < CLEAR;
        const isEdge = x === 0 || y === 0 || x === width - 1 || y === height - 1;
        clear += isClear;
        edge += isEdge;
        clearEdge += isEdge && isClear;
      }
    }
    return clear >= width * height * 0.2 && clearEdge >= edge * 0.3;
  }

  // A shadow is black too, but hardly any of it is solid. A photo in black and white is, but it has
  // many shades.
  function isFlatDarkGray({ data }) {
    const seen = [];
    const levels = Array(LEVELS).fill(0);
    let [gray, bright, solid] = [0, 0, 0];
    for (let i = 0; i < data.length; i += 4) {
      const [red, green, blue, alpha] = data.subarray(i, i + 4);
      if (alpha < CLEAR) continue;
      const light = luminance(red, green, blue);
      seen.push(light);
      gray += Math.max(red, green, blue) - Math.min(red, green, blue) <= MAX_CHROMA;
      bright += light > BRIGHT;
      if (alpha < SOLID) continue;
      solid += 1;
      levels[Math.floor((green * LEVELS) / 256)] += 1;
    }
    if (seen.length === 0) return false;
    seen.sort((a, b) => a - b);
    const mean = seen.reduce((sum, light) => sum + light, 0) / seen.length;
    const flat = levels.sort((a, b) => b - a).slice(0, FLAT_LEVELS);
    return (
      gray >= seen.length * 0.95 &&
      bright < seen.length * 0.03 &&
      mean <= DARK &&
      seen[Math.floor(seen.length * 0.9)] <= DARK &&
      solid >= seen.length * 0.4 &&
      flat.reduce((sum, count) => sum + count, 0) >= solid * 0.85
    );
  }

  // A scanner may not read a code whose colors are swapped. Codes change between ink and nothing
  // far more often than letters do: in both directions, or in one while the other never changes.
  function isCode({ width, height, data }) {
    const isInk = (x, y) => data[(y * width + x) * 4 + 3] >= 128;
    function changes(lines, length, at) {
      let [total, inked, repeated] = [0, 0, 0];
      for (let line = 0; line < lines; line += 1) {
        let [count, different, hasInk] = [0, 0, false];
        for (let i = 0; i < length; i += 1) {
          const ink = at(line, i);
          hasInk ||= ink;
          count += i > 0 && ink !== at(line, i - 1);
          different += line > 0 && ink !== at(line - 1, i);
        }
        total += count;
        inked += hasInk;
        repeated += hasInk && line > 0 && different <= length * 0.02;
      }
      return { each: total / Math.max(1, inked), repeated: repeated / Math.max(1, inked) };
    }
    const rows = changes(height, width, (y, x) => isInk(x, y));
    const columns = changes(width, height, (x, y) => isInk(x, y));
    const isBars = (lines) => lines.each >= 30 && lines.repeated >= 0.5;
    return (rows.each >= 6 && columns.each >= 6) || isBars(rows) || isBars(columns);
  }

  // The picture on the page may not be read back, because its address has another scheme than the
  // page. A copy that asks for that may. It comes through the same checks as the picture itself.
  window.gpuiIsDarkInk = async (picture) => {
    const { currentSrc, naturalWidth, naturalHeight } = picture;
    const isTiny = naturalWidth < MIN_SIDE || naturalHeight < MIN_SIDE;
    const isHuge = naturalWidth * naturalHeight > MAX_PIXELS;
    if (isTiny || isHuge || CANNOT_BE_TRANSPARENT.test(currentSrc)) return false;
    const copy = new Image();
    copy.crossOrigin = "anonymous";
    copy.src = currentSrc;
    await copy.decode();
    const pixels = sampled(copy);
    return hasClearBackground(pixels) && isFlatDarkGray(pixels) && !isCode(pixels);
  };
})();
