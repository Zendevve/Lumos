#!/usr/bin/env node
// Deterministic brand asset generator.
//
// Reads the canonical SVG masters in assets/branding (lumos-mark.svg,
// lumos-lockup.svg) and regenerates every generated binary artifact:
//   - lumos-lockup-light.svg / lumos-lockup-dark.svg (theme variants)
//   - app-icon.ico + app-icon-256.png (Windows executable icon)
//   - tray-mark-{light,dark}-taskbar.{png,rgba} (system tray icons)
//   - preview/contact-sheet.png (visual review sheet)
//
// Normal Cargo builds never need Node: everything generated here is
// committed. Run `node scripts/generate-brand-assets.mjs --check` to
// verify the committed outputs are up to date.
//
// Usage: node scripts/generate-brand-assets.mjs [--check]

import { readFileSync, writeFileSync, mkdirSync, existsSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import zlib from 'node:zlib';

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const BRANDING = join(REPO_ROOT, 'assets', 'branding');

// ---------------------------------------------------------------------------
// SVG parsing (our canonical SVGs use M/L/H/V/Z only, even-odd fills)
// ---------------------------------------------------------------------------

function parseViewBox(svg) {
  const m = svg.match(/viewBox="([\d.\-]+)\s+([\d.\-]+)\s+([\d.\-]+)\s+([\d.\-]+)"/);
  if (!m) throw new Error('SVG has no viewBox');
  return { x: parseFloat(m[1]), y: parseFloat(m[2]), w: parseFloat(m[3]), h: parseFloat(m[4]) };
}

function parsePathData(d) {
  const tokens = d.match(/[MLHVZ]|-?\d*\.?\d+(?:e[-+]?\d+)?/g) || [];
  const subpaths = [];
  let cmd = null;
  let cur = null;
  let start = null;
  let i = 0;
  const num = () => parseFloat(tokens[i++]);
  while (i < tokens.length) {
    if (/^[MLHVZ]$/.test(tokens[i])) { cmd = tokens[i++]; }
    else if (cmd === 'M') {
      const x = num(), y = num();
      if (cur) subpaths.push(cur);
      cur = [[x, y]]; start = [x, y]; cmd = 'L';
    } else if (cmd === 'L') {
      cur.push([num(), num()]);
    } else if (cmd === 'H') {
      cur.push([num(), cur[cur.length - 1][1]]);
    } else if (cmd === 'V') {
      cur.push([cur[cur.length - 1][0], num()]);
    } else if (cmd === 'Z') {
      if (cur) { subpaths.push(cur); cur = null; }
      cmd = null;
    } else {
      throw new Error(`unsupported path command ${cmd}`);
    }
  }
  if (cur) subpaths.push(cur);
  return subpaths;
}

function parseSvg(svg) {
  const viewBox = parseViewBox(svg);
  const shapes = [];
  for (const m of svg.matchAll(/<path[^>]*\bd="([^"]+)"/g)) {
    shapes.push(...parsePathData(m[1]));
  }
  if (!shapes.length) throw new Error('SVG has no <path> elements');
  return { viewBox, shapes };
}

function loadSvg(relPath) {
  return parseSvg(readFileSync(join(REPO_ROOT, relPath), 'utf8'));
}

// ---------------------------------------------------------------------------
// Rasterization: supersampled even-odd polygon fill
// ---------------------------------------------------------------------------

function insideEvenOdd(x, y, shapes) {
  let crossings = 0;
  for (const poly of shapes) {
    for (let j = 0, k = poly.length - 1; j < poly.length; k = j++) {
      const [x1, y1] = poly[k];
      const [x2, y2] = poly[j];
      if ((y1 > y) !== (y2 > y) && x < ((x2 - x1) * (y - y1)) / (y2 - y1) + x1) crossings++;
    }
  }
  return crossings % 2 === 1;
}

// Render a shape mask into a Uint8Array of alpha values (0..255),
// mapping viewBox coordinates onto a width x height pixel grid.
function renderMask(shapes, vb, width, height, supersample = 4) {
  const alpha = new Uint8Array(width * height);
  const sx = width / vb.w, sy = height / vb.h;
  for (let py = 0; py < height; py++) {
    for (let px = 0; px < width; px++) {
      let hits = 0;
      for (let syi = 0; syi < supersample; syi++) {
        for (let sxi = 0; sxi < supersample; sxi++) {
          const x = vb.x + ((px + (sxi + 0.5) / supersample) / sx);
          const y = vb.y + ((py + (syi + 0.5) / supersample) / sy);
          if (insideEvenOdd(x, y, shapes)) hits++;
        }
      }
      alpha[py * width + px] = Math.round((hits / (supersample * supersample)) * 255);
    }
  }
  return alpha;
}

// Render a shape mask with an optional transform from viewBox space to
// canvas pixels: canvasX = offsetX + shapeX * scale (same for Y).
function renderMaskTransformed(shapes, vb, width, height, scale, offsetX, offsetY, supersample = 4) {
  const alpha = new Uint8Array(width * height);
  for (let py = 0; py < height; py++) {
    for (let px = 0; px < width; px++) {
      let hits = 0;
      for (let syi = 0; syi < supersample; syi++) {
        for (let sxi = 0; sxi < supersample; sxi++) {
          const cx = px + (sxi + 0.5) / supersample;
          const cy = py + (syi + 0.5) / supersample;
          const x = vb.x + (cx - offsetX) / scale;
          const y = vb.y + (cy - offsetY) / scale;
          if (insideEvenOdd(x, y, shapes)) hits++;
        }
      }
      alpha[py * width + px] = Math.round((hits / (supersample * supersample)) * 255);
    }
  }
  return alpha;
}

function rgbaFromMask(mask, width, height, [r, g, b]) {
  const out = Buffer.alloc(width * height * 4);
  for (let i = 0; i < width * height; i++) {
    out[i * 4] = r; out[i * 4 + 1] = g; out[i * 4 + 2] = b; out[i * 4 + 3] = mask[i];
  }
  return out;
}

// ---------------------------------------------------------------------------
// PNG encoding (filter 0 rows, zlib level 9)
// ---------------------------------------------------------------------------

const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    t[n] = c >>> 0;
  }
  return t;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (const byte of buf) c = CRC_TABLE[(c ^ byte) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

function pngChunk(type, data) {
  const len = Buffer.alloc(4); len.writeUInt32BE(data.length);
  const typeBuf = Buffer.from(type, 'ascii');
  const crcBuf = Buffer.alloc(4); crcBuf.writeUInt32BE(crc32(Buffer.concat([typeBuf, data])));
  return Buffer.concat([len, typeBuf, data, crcBuf]);
}

function encodePng(width, height, rgba) {
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0); ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; ihdr[9] = 6; // 8-bit RGBA
  const raw = Buffer.alloc((width * 4 + 1) * height);
  for (let y = 0; y < height; y++) {
    raw[y * (width * 4 + 1)] = 0;
    rgba.copy(raw, y * (width * 4 + 1) + 1, y * width * 4, (y + 1) * width * 4);
  }
  return Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    pngChunk('IHDR', ihdr),
    pngChunk('IDAT', zlib.deflateSync(raw, { level: 9 })),
    pngChunk('IEND', Buffer.alloc(0)),
  ]);
}

// ---------------------------------------------------------------------------
// App icon: charcoal rounded-square tile with the white mark
// ---------------------------------------------------------------------------

const TILE_RGB = [0x0b, 0x0b, 0x0d];
const MARK_FRACTION = 0.62; // of tile height
const TILE_RADIUS = 0.22;   // fraction of tile size

function insideRoundedRect(cx, cy, size, radius) {
  const r = radius * size;
  const qx = Math.max(Math.abs(cx - size / 2) - (size / 2 - r), 0);
  const qy = Math.max(Math.abs(cy - size / 2) - (size / 2 - r), 0);
  return qx * qx + qy * qy <= r * r;
}

function renderAppIcon(mark, size, supersample = 4) {
  const { viewBox: vb, shapes } = mark;
  const out = Buffer.alloc(size * size * 4);
  const scale = (MARK_FRACTION * size) / vb.h;
  const offsetX = (size - vb.w * scale) / 2;
  const offsetY = (size - vb.h * scale) / 2;
  const markMask = renderMaskTransformed(shapes, vb, size, size, scale, offsetX, offsetY, supersample);
  for (let py = 0; py < size; py++) {
    for (let px = 0; px < size; px++) {
      let bgHits = 0, mkHits = 0;
      const total = supersample * supersample;
      for (let syi = 0; syi < supersample; syi++) {
        for (let sxi = 0; sxi < supersample; sxi++) {
          if (insideRoundedRect(px + (sxi + 0.5) / supersample, py + (syi + 0.5) / supersample, size, TILE_RADIUS)) bgHits++;
          // Mark subpixel hit: reuse the full-resolution coverage only via
          // the precomputed mask is too coarse; recompute directly.
          const cx = px + (sxi + 0.5) / supersample;
          const cy = py + (syi + 0.5) / supersample;
          if (insideEvenOdd(vb.x + (cx - offsetX) / scale, vb.y + (cy - offsetY) / scale, shapes)) mkHits++;
        }
      }
      const i = (py * size + px) * 4;
      const bgAlpha = Math.round((bgHits / total) * 255);
      const mkAlpha = Math.round((mkHits / total) * 255);
      // White mark over charcoal tile; mark coverage replaces bg where present.
      if (mkAlpha > 0) {
        const a = mkAlpha;
        out[i] = Math.round((255 * a + TILE_RGB[0] * (255 - a)) / 255);
        out[i + 1] = Math.round((255 * a + TILE_RGB[1] * (255 - a)) / 255);
        out[i + 2] = Math.round((255 * a + TILE_RGB[2] * (255 - a)) / 255);
        out[i + 3] = Math.max(bgAlpha, a);
      } else {
        out[i] = TILE_RGB[0]; out[i + 1] = TILE_RGB[1]; out[i + 2] = TILE_RGB[2]; out[i + 3] = bgAlpha;
      }
    }
  }
  // markMask computed above is intentionally unused beyond a shape sanity
  // check; the direct recomputation above is the authoritative render.
  void markMask;
  return out;
}

// ---------------------------------------------------------------------------
// ICO assembly (PNG frame for 256, 32-bit BMP DIB frames for the rest)
// ---------------------------------------------------------------------------

function bmpFrame(width, height, rgba) {
  const rowBytes = Math.ceil(width / 32) * 4;
  const andMask = Buffer.alloc(rowBytes * height);
  const xorData = Buffer.alloc(width * height * 4);
  for (let y = 0; y < height; y++) {
    const srcRow = height - 1 - y; // bottom-up
    for (let x = 0; x < width; x++) {
      const si = (srcRow * width + x) * 4;
      const di = (y * width + x) * 4;
      xorData[di] = rgba[si + 2]; xorData[di + 1] = rgba[si + 1];
      xorData[di + 2] = rgba[si]; xorData[di + 3] = rgba[si + 3];
      if (rgba[si + 3] < 128) andMask[y * rowBytes + (x >> 3)] |= 1 << (7 - (x & 7));
    }
  }
  const header = Buffer.alloc(40);
  header.writeUInt32LE(40, 0);
  header.writeUInt32LE(width, 4);
  header.writeUInt32LE(height * 2, 8);
  header.writeUInt16LE(1, 12);
  header.writeUInt16LE(32, 14);
  header.writeUInt32LE(xorData.length + andMask.length, 20);
  return Buffer.concat([header, xorData, andMask]);
}

function buildIco(frames) { // frames: [{size, rgba}] ascending
  const sorted = [...frames].sort((a, b) => b.size - a.size);
  const header = Buffer.alloc(6);
  header.writeUInt16LE(0, 0); header.writeUInt16LE(1, 2);
  header.writeUInt16LE(sorted.length, 4);
  const entries = [];
  const blobs = [];
  let offset = 6 + 16 * sorted.length;
  for (const f of sorted) {
    const blob = f.size === 256 ? encodePng(f.size, f.size, f.rgba) : bmpFrame(f.size, f.size, f.rgba);
    const entry = Buffer.alloc(16);
    entry[0] = f.size === 256 ? 0 : f.size;
    entry[1] = f.size === 256 ? 0 : f.size;
    entry[2] = 0; entry[3] = 0;
    entry.writeUInt16LE(1, 4); entry.writeUInt16LE(32, 6);
    entry.writeUInt32LE(blob.length, 8); entry.writeUInt32LE(offset, 12);
    entries.push(entry); blobs.push(blob); offset += blob.length;
  }
  return Buffer.concat([header, ...entries, ...blobs]);
}

// ---------------------------------------------------------------------------
// Contact sheet (visual review)
// ---------------------------------------------------------------------------

function blit(dst, dw, dh, src, sw, sh, x0, y0) {
  for (let y = 0; y < sh; y++) {
    for (let x = 0; x < sw; x++) {
      const si = (y * sw + x) * 4;
      if (src[si + 3] === 0) continue;
      const di = ((y0 + y) * dw + (x0 + x)) * 4;
      const a = src[si + 3] / 255;
      for (let c = 0; c < 3; c++) {
        dst[di + c] = Math.round(src[si + c] * a + dst[di + c] * (1 - a));
      }
      dst[di + 3] = 255;
    }
  }
}

function fillRect(buf, w, x0, y0, wRect, hRect, [r, g, b]) {
  for (let y = y0; y < y0 + hRect; y++) {
    for (let x = x0; x < x0 + wRect; x++) {
      const i = (y * w + x) * 4;
      buf[i] = r; buf[i + 1] = g; buf[i + 2] = b; buf[i + 3] = 255;
    }
  }
}

function renderContactSheet(mark, lockup) {
  const W = 1000, H = 700;
  const sheet = Buffer.alloc(W * H * 4);
  // Dark header band (top), light body below.
  fillRect(sheet, W, 0, 0, W, H, [0xfa, 0xf8, 0xf4]);
  fillRect(sheet, W, 0, 0, W, 300, [0x0b, 0x0b, 0x0d]);
  // Header: white lockup on the dark band (left), white mark alone (right).
  const darkLock = rgbaFromMask(renderMask(lockup.shapes, lockup.viewBox, 560, 170, 3), 560, 170, [0xf4, 0xf4, 0xf6]);
  blit(sheet, W, H, darkLock, 560, 170, 40, 65);
  const darkMark = rgbaFromMask(renderMask(mark.shapes, mark.viewBox, 200, 206, 3), 200, 206, [0xf4, 0xf4, 0xf6]);
  blit(sheet, W, H, darkMark, 200, 206, 760, 47);
  // Body: dark lockup + dark mark on light.
  const lightLock = rgbaFromMask(renderMask(lockup.shapes, lockup.viewBox, 560, 170, 3), 560, 170, [0x1c, 0x1a, 0x17]);
  blit(sheet, W, H, lightLock, 560, 170, 40, 365);
  const lightMark = rgbaFromMask(renderMask(mark.shapes, mark.viewBox, 200, 206, 3), 200, 206, [0x1c, 0x1a, 0x17]);
  blit(sheet, W, H, lightMark, 200, 206, 620, 340);
  // App icon sizes on light, along the bottom.
  let x = 40;
  for (const s of [128, 64, 32, 16]) {
    const icon = renderAppIcon(mark, s, 4);
    blit(sheet, W, H, icon, s, s, x, 586);
    x += s + 24;
  }
  // Tray variants on taskbar-color swatches, bottom right.
  fillRect(sheet, W, 760, 556, 96, 96, [0x1b, 0x1b, 0x22]);
  blit(sheet, W, H, renderTray(mark, [0xf4, 0xf4, 0xf6]), 32, 32, 792, 588);
  fillRect(sheet, W, 880, 556, 96, 96, [0xfa, 0xf8, 0xf4]);
  blit(sheet, W, H, renderTray(mark, [0x1c, 0x1a, 0x17]), 32, 32, 912, 588);
  return encodePng(W, H, sheet);
}

function renderTray(mark, rgb) {
  const size = 32;
  const scale = (0.78 * size) / mark.viewBox.h;
  const offsetX = (size - mark.viewBox.w * scale) / 2;
  const offsetY = (size - mark.viewBox.h * scale) / 2;
  const mask = renderMaskTransformed(mark.shapes, mark.viewBox, size, size, scale, offsetX, offsetY, 8);
  return rgbaFromMask(mask, size, size, rgb);
}

// ---------------------------------------------------------------------------
// Outputs
// ---------------------------------------------------------------------------

function themeVariant(canonicalSvg, fill) {
  return canonicalSvg.replace(
    /fill="#[0-9a-fA-F]{6}"/,
    `fill="${fill}"`,
  );
}

function generate() {
  const mark = loadSvg('assets/branding/lumos-mark.svg');
  const lockup = loadSvg('assets/branding/lumos-lockup.svg');
  const lockupSvg = readFileSync(join(BRANDING, 'lumos-lockup.svg'), 'utf8');
  const header = '<!-- Generated by scripts/generate-brand-assets.mjs from assets/branding/lumos-lockup.svg. Do not edit by hand. -->\n';

  const outputs = new Map();
  outputs.set('assets/branding/lumos-lockup-light.svg', Buffer.from(header + themeVariant(lockupSvg, '#1C1A17')));
  outputs.set('assets/branding/lumos-lockup-dark.svg', Buffer.from(header + themeVariant(lockupSvg, '#F4F4F6')));

  const frames = [];
  for (const size of [16, 20, 24, 32, 40, 48, 64, 128, 256]) {
    frames.push({ size, rgba: renderAppIcon(mark, size, 4) });
  }
  outputs.set('assets/branding/app-icon.ico', buildIco(frames));
  outputs.set('assets/branding/app-icon-256.png', encodePng(256, 256, frames.find(f => f.size === 256).rgba));

  const trayLight = renderTray(mark, [0x1c, 0x1a, 0x17]); // dark mark for light taskbar
  const trayDark = renderTray(mark, [0xf4, 0xf4, 0xf6]);  // light mark for dark taskbar
  outputs.set('assets/branding/tray-mark-light-taskbar.png', encodePng(32, 32, trayLight));
  outputs.set('assets/branding/tray-mark-light-taskbar.rgba', Buffer.from(trayLight));
  outputs.set('assets/branding/tray-mark-dark-taskbar.png', encodePng(32, 32, trayDark));
  outputs.set('assets/branding/tray-mark-dark-taskbar.rgba', Buffer.from(trayDark));

  outputs.set('assets/branding/preview/contact-sheet.png', renderContactSheet(mark, lockup));
  return outputs;
}

function main() {
  const check = process.argv.includes('--check');
  const outputs = generate();
  const stale = [];
  for (const [rel, buf] of outputs) {
    const dest = join(REPO_ROOT, rel);
    if (check) {
      if (!existsSync(dest) || !readFileSync(dest).equals(buf)) stale.push(rel);
    } else {
      mkdirSync(dirname(dest), { recursive: true });
      writeFileSync(dest, buf);
    }
  }
  if (check) {
    if (stale.length) {
      console.error(`Stale generated assets (run: node scripts/generate-brand-assets.mjs):\n  ${stale.join('\n  ')}`);
      process.exit(1);
    }
    console.log(`All ${outputs.size} generated brand assets are up to date.`);
  } else {
    console.log(`Wrote ${outputs.size} generated brand assets.`);
  }
}

main();
