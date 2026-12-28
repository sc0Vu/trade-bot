"use strict";
// The strategy's own chart lines (`/overlays`) on a Lightweight Charts chart, shared by the
// dashboard (`/`) and the full chart (`/chart`): price lines over the bars in the first pane,
// each oscillator (a line with `pane`) in its own pane below with its dashed levels, histograms
// coloured by sign. Decimal strings become numbers for drawing only.
// eslint-disable-next-line no-unused-vars
const StrategyLines = (() => {
  const COLORS = ["#f59e0b", "#a855f7", "#14b8a6", "#ec4899", "#84cc16", "#94a3b8"];

  /// Removes what an earlier `draw` added (`old`, the Map it returned) and every pane below the
  /// first, then draws `lines`. `opt.css(name)` reads a CSS variable; `opt.hidden` = names drawn
  /// invisible; `opt.stretch(n)` = [first pane, each oscillator pane] stretch factors for n
  /// oscillator panes. Returns name → series, in the order drawn.
  function draw(chart, old, lines, opt) {
    const L = LightweightCharts, css = opt.css, hidden = opt.hidden || new Set();
    for (const s of old.values()) chart.removeSeries(s);
    while (chart.panes().length > 1) chart.removePane(chart.panes().length - 1);
    const osc = [];
    for (const l of lines) if (l.pane && !osc.includes(l.pane)) osc.push(l.pane);
    const out = new Map(), leveled = new Set();
    let k = 0;
    for (const line of lines) {
      const pane = line.pane ? 1 + osc.indexOf(line.pane) : 0;
      const color = COLORS[k++ % COLORS.length];
      const s = line.histogram
        ? chart.addSeries(L.HistogramSeries, { color: css("--muted"), priceLineVisible: false, lastValueVisible: false,
            visible: !hidden.has(line.name) }, pane)
        : chart.addSeries(L.LineSeries, { color, lineWidth: 1.5, priceLineVisible: false, lastValueVisible: false,
            crosshairMarkerVisible: false, visible: !hidden.has(line.name) }, pane);
      s.setData(line.points.map(([t, v]) => line.histogram
        ? { time: Math.floor(t / 1000), value: +v, color: (+v >= 0 ? css("--good") : css("--bad")) + "99" }
        : { time: Math.floor(t / 1000), value: +v }));
      if (line.pane && !leveled.has(line.pane)) {
        leveled.add(line.pane);
        for (const lv of line.levels) s.createPriceLine({ price: +lv, color: css("--muted"), lineWidth: 1,
          lineStyle: L.LineStyle.Dashed, axisLabelVisible: true, title: "" });
      }
      out.set(line.name, s);
    }
    const panes = chart.panes();
    if (osc.length) {
      const [first, each] = opt.stretch(osc.length);
      panes[0].setStretchFactor(first);
      for (let i = 1; i < panes.length; i++) panes[i].setStretchFactor(each);
    }
    return out;
  }

  return { COLORS, draw };
})();
