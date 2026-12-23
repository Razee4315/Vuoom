// One 1200×630 social card per page, drawn at build time. The homepage gets the poster;
// every other page gets its colour world and its one big line.
import type { APIRoute, GetStaticPaths } from 'astro';
import { readFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import satori from 'satori';
import { Resvg } from '@resvg/resvg-js';
import { PAGES, ogSlug } from '../../data/pages';
import { BLUE, COAL, CORAL, FIELD, INK, MINT, RED, YELLOW } from '../../take/palette';
import { layoutWord } from '../../take/word';

const require = createRequire(import.meta.url);
let type: Promise<Buffer> | undefined;
const load = () => (type ??= readFile(require.resolve('@fontsource/geist/files/geist-latin-600-normal.woff')));

const WORLD: Record<string, [ground: string, ink: string]> = {
  '/features/auto-zoom/': [BLUE, '#fff'],
  '/features/gif-export/': [CORAL, INK],
  '/features/captions/': [MINT, INK],
  '/features/editor/': [YELLOW, INK],
  '/features/audio-and-webcam/': [RED, '#fff'],
  '/download/': [BLUE, '#fff'],
  '/compare/': [COAL, '#fff'],
  '/compare/screen-studio/': [COAL, '#fff'],
  '/compare/cap/': [COAL, '#fff'],
  '/compare/obs/': [COAL, '#fff'],
  '/compare/screentogif/': [COAL, '#fff'],
};

export const getStaticPaths: GetStaticPaths = () =>
  Object.entries(PAGES).map(([path, meta]) => ({
    params: { slug: ogSlug(path) },
    props: { path, title: meta.og },
  }));

type El = { type: string; props: Record<string, unknown> };
const h = (tag: string, style: Record<string, unknown>, children?: unknown, extra: Record<string, unknown> = {}): El => ({
  type: tag,
  props: { style, children, ...extra },
});

export const GET: APIRoute = async ({ props }) => {
  const { path, title } = props as { path: string; title: string };
  const font = await load();
  const home = path === '/';
  const [ground, ink] = WORLD[path] ?? [FIELD, INK];

  const word = layoutWord(2400, 1260, { x0: 48, y0: 52, x1: 1152, y1: 492 }, [1, 1, 1, 1, 1]);
  const chips: Record<string, string> = { zoom: BLUE, pointer: COAL, voice: MINT, cut: YELLOW, export: CORAL };
  const poster = h('svg', { position: 'absolute', left: 0, top: 0 }, [
    h('path', {}, undefined, { d: word.d, fill: 'none', stroke: INK, 'stroke-width': word.stroke, 'stroke-linecap': 'round', 'stroke-linejoin': 'round' }),
    h('circle', {}, undefined, { cx: word.dot.x, cy: word.dot.y, r: word.dot.r, fill: RED }),
    ...word.slots
      .filter((s) => !s.r)
      .map((s) => h('rect', {}, undefined, { x: s.x - s.w / 2, y: s.y - s.h / 2, width: s.w, height: s.h, rx: 5, fill: chips[s.id] })),
  ], { width: 1200, height: 630, viewBox: '0 0 1200 630' });
  const mark = h('svg', { position: 'absolute', left: 36, top: 34 }, [
    h('path', {}, undefined, { d: 'M305 338 512 722 700 373', fill: 'none', stroke: ink, 'stroke-width': 104, 'stroke-linecap': 'round', 'stroke-linejoin': 'round' }),
    h('circle', {}, undefined, { cx: 719, cy: 338, r: 100, fill: ground === RED ? '#fff' : RED }),
  ], { width: 110, height: 110, viewBox: '0 0 1024 1024' });

  const size = title.length > 34 ? 104 : title.length > 22 ? 124 : 148;
  const tree = h('div', { width: 1200, height: 630, display: 'flex', background: ground, position: 'relative', fontFamily: 'Geist' }, home
    ? [poster, h('div', { position: 'absolute', left: 48, bottom: 42, fontSize: 42, letterSpacing: -1.8, color: INK }, 'Screen recordings that zoom where it matters.')]
    : [
        mark,
        h('div', { position: 'absolute', left: 56, bottom: 52, width: 1080, display: 'flex', fontSize: size, lineHeight: 0.94, letterSpacing: -size * 0.058, color: ink }, title),
      ]);

  const svg = await satori(tree as never, {
    width: 1200,
    height: 630,
    fonts: [{ name: 'Geist', data: font, weight: 600, style: 'normal' }],
  });
  const png = new Resvg(svg, { fitTo: { mode: 'width', value: 1200 } }).render().asPng();
  return new Response(new Uint8Array(png), { headers: { 'Content-Type': 'image/png' } });
};
