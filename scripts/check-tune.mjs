#!/usr/bin/env node
// The editor's curve and edge maths on drawn pictures with a known answer: a
// snapped or traced line has to land on the edge that was drawn. Also parses
// the whole page script. Usage: node scripts/check-tune.mjs
import {readFileSync} from 'node:fs';

const page = readFileSync(new URL('../src/assets/tune.html', import.meta.url), 'utf8');
const script = page.slice(page.indexOf('<script>') + 8, page.lastIndexOf('</script>'));
new Function(script);

const head = '// ---------------------------------------------------------------- curves and edges';
const from = script.indexOf(head);
const to = script.indexOf('\n// ----------------------------------------------------------------', from + head.length);
const lib = new Function(`${script.slice(from, to)}
return {wrapDeg, lerpDeg, spanOf, spanX, spanY, spanDX, spanDY, rdpIdx, fitSpline, snapPolyline, gradField, edgeNearF, Livewire};`)();

let failed = 0;
function check(name, ok, detail) {
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${detail ? `: ${detail}` : ''}`);
  if (!ok) failed++;
}
const mean = a => a.reduce((s, v) => s + v, 0) / a.length;
const max = a => a.reduce((m, v) => Math.max(m, v), 0);

// W x H from colour(x, y) -> [r, g, b], with seeded noise and the one-pixel
// blur the page gives the picture it reads
function picture(W, H, colour, noise = 8) {
  let seed = 7;
  const rnd = () => (seed = (seed * 1103515245 + 12345) >>> 0) / 2 ** 32 - 0.5;
  let f = new Float32Array(W * H * 3);
  for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
    const c = colour(x, y);
    for (let k = 0; k < 3; k++) f[(y * W + x) * 3 + k] = c[k] + noise * 2 * rnd();
  }
  const taps = [1, 4, 6, 4, 1];
  for (const [sx, sy] of [[1, 0], [0, 1]]) {
    const g = new Float32Array(f.length);
    for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) for (let k = 0; k < 3; k++) {
      let s = 0;
      for (let t = -2; t <= 2; t++) {
        const xx = Math.min(W - 1, Math.max(0, x + t * sx)), yy = Math.min(H - 1, Math.max(0, y + t * sy));
        s += taps[t + 2] * f[(yy * W + xx) * 3 + k];
      }
      g[(y * W + x) * 3 + k] = s / 16;
    }
    f = g;
  }
  const px = new Uint8ClampedArray(W * H * 4);
  for (let i = 0; i < W * H; i++) { px.set([f[i * 3], f[i * 3 + 1], f[i * 3 + 2]], i * 4); px[i * 4 + 3] = 255; }
  return {W, H, px, grad: null};
}
// Antialiased: how much of pixel (x, y) lies past a boundary at distance d
const cover = d => Math.min(1, Math.max(0, d + 0.5));
const mix = (a, b, t) => a.map((v, k) => v + (b[k] - v) * t);
// The spline through control points, densely, as the editor hands it over
function dense(ctrl, per = 16) {
  const o = new Float64Array(8), out = [];
  for (let i = 0; i + 1 < ctrl.length; i++) {
    lib.spanOf(ctrl, i, o);
    for (let k = 0; k < per; k++) out.push({x: lib.spanX(o, k / per), y: lib.spanY(o, k / per)});
  }
  out.push({...ctrl[ctrl.length - 1]});
  return out;
}

// A ridge: sky over ground along a wavy line
const ridge = x => 160 + 45 * Math.sin(x / 55) + 12 * Math.sin(x / 13);
const ridgePic = picture(480, 320, (x, y) => mix([200, 190, 170], [60, 70, 50], cover(y - ridge(x))));
{
  const guide = [];
  for (let x = 20; x <= 460; x += 40) guide.push({x, y: ridge(x) + 7 + (x % 80 ? 3 : -3)});
  const out = lib.snapPolyline(ridgePic, dense(guide), false, 16, 0.15);
  const err = out.slice(3, -3).map(q => Math.abs(q.y - ridge(q.x)));
  check('snap lands on a ridge from 7 px off', out && mean(err) < 0.6 && max(err) < 2, `mean ${mean(err).toFixed(2)} max ${max(err).toFixed(2)} px`);
  check('snap keeps its place along the line', out[0].u === 0 && Math.abs(out[out.length - 1].u - 1) < 1e-6);
}

// A disc, traced closed from outside and open along three quarters of it:
// an outline that turns back on itself in x
const disc = picture(320, 320, (x, y) => mix([40, 40, 60], [220, 215, 200], cover(90 - Math.hypot(x - 160, y - 160))));
const onDisc = pts => pts.map(q => Math.abs(Math.hypot(q.x - 160, q.y - 160) - 90));
{
  const ring = Array.from({length: 9}, (_, i) => ({x: 160 + 102 * Math.cos(i * 2 * Math.PI / 9), y: 160 + 102 * Math.sin(i * 2 * Math.PI / 9)}));
  const out = lib.snapPolyline(disc, ring, true, 20, 0.15);
  const err = onDisc(out);
  check('snap closes a loop onto a disc from 12 px out', mean(err) < 0.6 && max(err) < 2, `mean ${mean(err).toFixed(2)} max ${max(err).toFixed(2)} px`);
  const arc = Array.from({length: 10}, (_, i) => ({x: 160 + 98 * Math.cos(i * 1.5 * Math.PI / 9), y: 160 + 98 * Math.sin(i * 1.5 * Math.PI / 9)}));
  const open = onDisc(lib.snapPolyline(disc, dense(arc), false, 16, 0.15).slice(3, -3));
  check('snap follows an open arc that doubles back', mean(open) < 0.6 && max(open) < 2, `mean ${mean(open).toFixed(2)} max ${max(open).toFixed(2)} px`);
}

// A dark line three pixels wide: the snap must hold one of its two edges, not
// hop between them
const wire = x => 160 + 30 * Math.sin(x / 60);
const wirePic = picture(480, 320, (x, y) => mix([150, 150, 150], [30, 30, 30], Math.min(cover(y - (wire(x) - 1.5)), cover(wire(x) + 1.5 - y))));
{
  const guide = [];
  for (let x = 20; x <= 460; x += 40) guide.push({x, y: wire(x) + 6});
  const side = lib.snapPolyline(wirePic, dense(guide), false, 14, 0.15).slice(3, -3).map(q => q.y - wire(q.x));
  const m = mean(side), sd = Math.sqrt(mean(side.map(v => (v - m) ** 2)));
  check('snap keeps to one edge of a thin line', Math.abs(m) > 0.6 && Math.abs(m) < 2.5 && sd < 0.6, `offset ${m.toFixed(2)} spread ${sd.toFixed(2)} px`);
}

// The magnetic trace along the ridge, end to end
{
  const lw = new lib.Livewire(ridgePic), W = ridgePic.W;
  const [x0, y0] = lib.edgeNearF(ridgePic, 12, ridge(12) + 3, 5);
  check('a click snaps to the edge beside it', Math.abs(y0 - ridge(x0)) < 1.5, `${(y0 - ridge(x0)).toFixed(2)} px`);
  lw.start(x0, y0);
  const target = lw.index(468, ridge(468));
  const reached = lw.grow(target, Infinity);
  const route = lw.route(target).map(v => ({x: v % W, y: Math.floor(v / W)}));
  const line = Array.from({length: 4800}, (_, i) => ({x: i / 10, y: ridge(i / 10)}));
  const err = route.map(q => Math.sqrt(Math.min(...line.map(c => (c.x - q.x) ** 2 + (c.y - q.y) ** 2))));
  check('the trace follows the ridge', reached && mean(err) < 0.8 && max(err) < 2.5, `mean ${mean(err).toFixed(2)} max ${max(err).toFixed(2)} px over ${route.length}`);
  lw.start(x0, y0);
  check('a budget stops the search early', !lw.grow(target, 50));
}

// A trace trained on the edge under its anchor keeps to that edge where a
// brighter one runs beside it or stands on it, and still follows one that
// strengthens along the way, if less tightly
{
  const along = (pic, train) => {
    const lw = new lib.Livewire(pic), W = pic.W, x0 = 12, x1 = 468;
    if (train) lw.train(lw.levelOf([lw.index(x0, ridge(x0))]));
    lw.start(x0, ridge(x0));
    const target = lw.index(x1, ridge(x1));
    lw.grow(target, Infinity);
    const route = lw.route(target).map(v => ({x: v % W, y: Math.floor(v / W)}));
    const line = Array.from({length: 4561}, (_, i) => ({x: x0 + i / 10, y: ridge(x0 + i / 10)}));
    return route.map(q => Math.sqrt(Math.min(...line.map(c => (c.x - q.x) ** 2 + (c.y - q.y) ** 2))));
  };
  const shore = picture(480, 320, (x, y) => y < ridge(x) ? mix([120, 125, 110], [80, 90, 70], cover(y - ridge(x))) : mix([80, 90, 70], [210, 215, 230], cover(y - ridge(x) - 12)));
  const trees = picture(480, 320, (x, y) => (x % 30) < 4 && y > ridge(x) - 26 && y < ridge(x) + 2 ? [25, 30, 25] : mix([200, 190, 170], [60, 70, 50], cover(y - ridge(x))));
  const rising = picture(480, 320, (x, y) => mix(mix([60, 70, 50], [200, 190, 170], 0.25 + 0.75 * x / 480), [60, 70, 50], cover(y - ridge(x))));
  for (const [name, pic, worst] of [['a brighter shoreline below', shore, 2], ['trees standing on it', trees, 3], ['an edge strengthening fourfold', rising, 3]]) {
    const err = along(pic, true);
    check(`a trained trace keeps to its ridge past ${name}`, mean(err) < 1.5 && max(err) < worst, `mean ${mean(err).toFixed(2)} max ${max(err).toFixed(2)} px`);
  }
  check('untrained, the brighter shoreline takes the route', mean(along(shore, false)) > 5);
}

// Simplifying keeps the spline within eps of the detail it replaces
{
  const pts = Array.from({length: 600}, (_, x) => ({x, y: 100 + 40 * Math.sin(x / 50)}));
  const keep = lib.fitSpline(pts, 0.5), ctrl = keep.map(i => pts[i]);
  const curve = dense(ctrl, 64), err = [];
  for (const p of pts) {
    let b = Infinity;
    for (let k = 0; k + 1 < curve.length; k++) {
      const a = curve[k], c = curve[k + 1], dx = c.x - a.x, dy = c.y - a.y, l2 = dx * dx + dy * dy;
      const u = l2 ? Math.min(1, Math.max(0, ((p.x - a.x) * dx + (p.y - a.y) * dy) / l2)) : 0;
      b = Math.min(b, Math.hypot(a.x + dx * u - p.x, a.y + dy * u - p.y));
    }
    err.push(b);
  }
  check('a fitted spline keeps few points and stays close', keep.length < 40 && max(err) < 0.5, `${keep.length} of ${pts.length} points, max ${max(err).toFixed(2)} px`);
}

// The segment maths matches curve.rs: Catmull-Rom at tension 0, a straight
// chord between two corners, angles blended the short way
{
  const p = [{x: 0.1, y: -0.4}, {x: 0.3, y: 0.2}, {x: 0.7, y: -0.1}, {x: 0.9, y: 0.6}], o = new Float64Array(8);
  lib.spanOf(p, 1, o);
  const t = 0.3, cr = i => 0.5 * (2 * p[1][i] + (p[2][i] - p[0][i]) * t + (2 * p[0][i] - 5 * p[1][i] + 4 * p[2][i] - p[3][i]) * t * t + (3 * p[1][i] - p[0][i] - 3 * p[2][i] + p[3][i]) * t ** 3);
  check('tension 0 is Catmull-Rom', Math.abs(lib.spanX(o, t) - cr('x')) < 1e-9 && Math.abs(lib.spanY(o, t) - cr('y')) < 1e-9);
  const c = [{x: 0, y: 0, t: 1}, {x: 10, y: 5, t: 1}, {x: 20, y: 0, t: 1}];
  lib.spanOf(c, 0, o);
  check('tension 1 runs straight between corners', Math.abs(lib.spanY(o, 0.37) - 0.5 * lib.spanX(o, 0.37)) < 1e-9);
  check('angles blend the short way', Math.abs(lib.lerpDeg(170, -170, 0.5) - 180) < 1e-9 && lib.wrapDeg(190) === -170);
}
// The tangent bars lean from is the curve's own derivative, corners included
{
  const P = [{x: 0, y: 0, t: 0}, {x: 100, y: 40, t: 0.3}, {x: 180, y: -20, t: 1}, {x: 260, y: 30, t: -0.5}], o = new Float64Array(8), h = 1e-5;
  let worst = 0;
  for (let i = 0; i < P.length - 1; i++) {
    lib.spanOf(P, i, o);
    for (let t = 0.05; t < 1; t += 0.1) {
      const fx = (lib.spanX(o, t + h) - lib.spanX(o, t - h)) / (2 * h), fy = (lib.spanY(o, t + h) - lib.spanY(o, t - h)) / (2 * h);
      worst = Math.max(worst, Math.abs(fx - lib.spanDX(o, t)), Math.abs(fy - lib.spanDY(o, t)));
    }
  }
  check('the tangent is the curve\'s derivative', worst < 1e-4, `off by ${worst.toExponential(1)} px`);
}

process.exit(failed ? 1 : 0);
