// Dashboard charts drawn as local SVG. Every label is set through textContent.
const SVG_NS = 'http://www.w3.org/2000/svg';
export const SAMPLE_MS = 5000;
export const WINDOW_MS = 5 * 60 * 1000;
// A longer pause (another screen, a closed session) breaks the line instead of inventing data.
const MAX_GAP_MS = SAMPLE_MS * 3;

// PostgreSQL counts transactions since the last statistics reset; the chart shows the pace
// between two samples. A counter that went back was reset, and a long pause has no known pace.
export function transactionRates(samples) {
  return samples.map((sample, index) => {
    const previous = samples[index - 1];
    const elapsed = previous ? sample.at - previous.at : 0;
    const known = elapsed > 0 && elapsed <= MAX_GAP_MS && sample.commits >= previous.commits && sample.rollbacks >= previous.rollbacks;
    const rate = (key) => (known ? ((sample[key] - previous[key]) * 1000) / elapsed : null);
    return { at: sample.at, commits: rate('commits'), rollbacks: rate('rollbacks') };
  });
}

export function addSample(samples, sample) {
  return [...samples.filter((item) => item.at >= sample.at - WINDOW_MS && item.at < sample.at), sample];
}

// Top of the scale: 1, 2 or 5 times a power of ten, and at least 4 so whole counts keep whole ticks.
export function niceMaximum(value) {
  if (!(value > 4)) return 4;
  const power = 10 ** Math.floor(Math.log10(value));
  return [1, 2, 4, 5, 10].map((step) => step * power).find((step) => step >= value);
}

export function linePath(points, key, x, y) {
  let path = '';
  let last = null;
  for (const point of points) {
    if (point[key] === null || point[key] === undefined) { last = null; continue; }
    path += `${last !== null && point.at - last <= MAX_GAP_MS ? 'L' : 'M'}${x(point.at).toFixed(1)} ${y(point[key]).toFixed(1)}`;
    last = point.at;
  }
  return path;
}

function svgElement(name, attributes = {}, text = null) {
  const element = document.createElementNS(SVG_NS, name);
  for (const [key, value] of Object.entries(attributes)) element.setAttribute(key, value);
  if (text !== null) element.textContent = text;
  return element;
}

function htmlElement(name, className, text = null) {
  const element = document.createElement(name);
  if (className) element.className = className;
  if (text !== null) element.textContent = text;
  return element;
}

// `series` holds up to three `{ key, label }`, colored by position. `update(points)` redraws.
export function lineChart({ title, series, format, labels, locale }) {
  const panel = htmlElement('section', 'data-panel chart-panel');
  const legend = htmlElement('div', 'chart-legend');
  const values = series.map(({ label }, index) => {
    const item = htmlElement('span', 'chart-legend-item');
    const value = htmlElement('strong', '', '—');
    item.append(htmlElement('i', `chart-key series-${index + 1}`), htmlElement('span', '', label), value);
    legend.append(item);
    return value;
  });
  const plot = htmlElement('div', 'chart-plot');
  const svg = svgElement('svg', { role: 'img', tabindex: '0' });
  const tooltip = htmlElement('div', 'chart-tooltip');
  tooltip.hidden = true;
  plot.append(svg, tooltip);
  panel.append(htmlElement('h3', '', title), legend, plot);
  let points = [];
  let hovered = null;
  const time = new Intl.DateTimeFormat(locale, { hour: '2-digit', minute: '2-digit', second: '2-digit' });
  const known = () => points.filter((point) => series.some(({ key }) => point[key] !== null));

  function draw() {
    const width = plot.clientWidth;
    const height = plot.clientHeight;
    if (!width || !height) return;
    const area = { left: 40, right: width - 12, top: 10, bottom: height - 24 };
    const end = points.at(-1)?.at ?? Date.now();
    const maximum = niceMaximum(Math.max(0, ...points.flatMap((point) => series.map(({ key }) => point[key] ?? 0))));
    const x = (at) => area.right - ((end - at) / WINDOW_MS) * (area.right - area.left);
    const y = (value) => area.bottom - (value / maximum) * (area.bottom - area.top);
    svg.setAttribute('viewBox', `0 0 ${width} ${height}`);
    svg.replaceChildren();
    for (const share of [0, 0.5, 1]) {
      const at = y(maximum * share);
      svg.append(svgElement('line', { class: 'chart-gridline', x1: area.left, x2: area.right, y1: at, y2: at }));
      svg.append(svgElement('text', { class: 'chart-tick', x: area.left - 8, y: at + 4, 'text-anchor': 'end' }, format(maximum * share)));
    }
    svg.append(svgElement('text', { class: 'chart-tick', x: area.left, y: height - 6 }, labels.start));
    svg.append(svgElement('text', { class: 'chart-tick', x: area.right, y: height - 6, 'text-anchor': 'end' }, labels.now));
    const shown = known();
    if (!shown.length) svg.append(svgElement('text', { class: 'chart-empty', x: (area.left + area.right) / 2, y: (area.top + area.bottom) / 2 - 10, 'text-anchor': 'middle' }, labels.collecting));
    series.forEach(({ key }, index) => {
      svg.append(svgElement('path', { class: `chart-line series-${index + 1}`, d: linePath(points, key, x, y) }));
      const last = shown.at(-1);
      if (last && last[key] !== null) svg.append(svgElement('circle', { class: `chart-dot series-${index + 1}`, cx: x(last.at), cy: y(last[key]), r: 4 }));
    });
    const current = hovered === null ? null : shown.find((point) => point.at === hovered);
    tooltip.hidden = !current;
    if (!current) return;
    svg.append(svgElement('line', { class: 'chart-crosshair', x1: x(current.at), x2: x(current.at), y1: area.top, y2: area.bottom }));
    tooltip.replaceChildren(htmlElement('small', '', time.format(current.at)));
    series.forEach(({ key, label }, index) => {
      const row = htmlElement('span', 'chart-legend-item');
      row.append(htmlElement('i', `chart-key series-${index + 1}`), htmlElement('span', '', label), htmlElement('strong', '', current[key] === null ? '—' : format(current[key])));
      tooltip.append(row);
      if (current[key] !== null) svg.append(svgElement('circle', { class: `chart-dot series-${index + 1}`, cx: x(current.at), cy: y(current[key]), r: 4 }));
    });
    const half = tooltip.offsetWidth / 2;
    tooltip.style.left = `${Math.max(half, Math.min(width - half, x(current.at)))}px`;
  }

  function hover(position) {
    const shown = known();
    if (!shown.length) return;
    const end = points.at(-1).at;
    const at = end - ((plot.clientWidth - 12 - position) / (plot.clientWidth - 52)) * WINDOW_MS;
    hovered = shown.reduce((best, point) => (Math.abs(point.at - at) < Math.abs(best.at - at) ? point : best)).at;
    draw();
  }
  const leave = () => { hovered = null; draw(); };
  plot.addEventListener('pointermove', (event) => hover(event.clientX - plot.getBoundingClientRect().left));
  plot.addEventListener('pointerleave', leave);
  svg.addEventListener('blur', leave);
  svg.addEventListener('keydown', (event) => {
    if (!['ArrowLeft', 'ArrowRight'].includes(event.key)) return;
    event.preventDefault();
    const shown = known();
    if (!shown.length) return;
    const index = shown.findIndex((point) => point.at === hovered);
    const next = index < 0 ? shown.length - 1 : index + (event.key === 'ArrowRight' ? 1 : -1);
    hovered = shown[Math.max(0, Math.min(shown.length - 1, next))].at;
    draw();
  });
  new ResizeObserver(draw).observe(plot);

  return {
    element: panel,
    update(next) {
      points = next;
      const last = points.at(-1);
      const current = series.map(({ key }) => (last && last[key] !== null ? format(last[key]) : '—'));
      current.forEach((text, index) => { values[index].textContent = text; });
      svg.setAttribute('aria-label', `${title}: ${series.map(({ label }, index) => `${label} ${current[index]}`).join(', ')}`);
      draw();
    },
  };
}

// `rows` holds `{ label, value, text }`; the text beside each bar carries the exact value.
export function barChart({ title, rows, empty }) {
  const panel = htmlElement('section', 'data-panel chart-panel');
  panel.append(htmlElement('h3', '', title));
  if (!rows.length) panel.append(htmlElement('p', 'chart-note', empty));
  const maximum = Math.max(1, ...rows.map((row) => row.value));
  for (const { label, value, text } of rows) {
    const row = htmlElement('div', 'chart-bar-row');
    row.title = `${label} · ${text}`;
    const track = htmlElement('span', 'chart-bar-track');
    const bar = htmlElement('i', 'chart-bar');
    bar.style.width = `${(value / maximum) * 100}%`;
    track.append(bar);
    row.append(htmlElement('span', 'chart-bar-label', label), track, htmlElement('strong', '', text));
    panel.append(row);
  }
  return panel;
}

export function usageMeter() {
  const element = htmlElement('div', 'chart-meter');
  const text = htmlElement('span', '');
  const track = htmlElement('span', 'chart-bar-track');
  const bar = htmlElement('i', 'chart-bar');
  track.append(bar);
  element.append(text, track);
  return {
    element,
    update(used, limit, label) {
      const share = limit > 0 ? Math.min(1, used / limit) : 0;
      text.textContent = label;
      bar.style.width = `${share * 100}%`;
      element.classList.toggle('near-limit', share >= 0.8);
    },
  };
}
