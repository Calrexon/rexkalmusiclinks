// Renders the RezaletLink Discord bot avatar and profile banner to PNG.
import { Resvg } from '@resvg/resvg-js';
import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const OUT = process.argv[2];
mkdirSync(OUT, { recursive: true });

const F = 'node_modules/@expo-google-fonts';
const fonts = [
  `${F}/manrope/800ExtraBold/Manrope_800ExtraBold.ttf`,
  `${F}/dm-sans/400Regular/DMSans_400Regular.ttf`,
  `${F}/dm-sans/500Medium/DMSans_500Medium.ttf`,
  `${F}/jetbrains-mono/500Medium/JetBrainsMono_500Medium.ttf`,
];

const ACCENT = '#ff7951';
// The mascot's own orange, as in RezaletBot's logo (website/public/brand/monster): a little deeper
// than the site accent.
const MASCOT = '#fb6a2e';

// The mark (website/public/brand/rezaletlink/mark.svg), drawn in a 512 box.
const MARK = `
  <path fill="${MASCOT}" d="M243 46 C300 40 360 70 380 120 C442 150 472 212 470 282 C468 382 392 450 300 468 C250 478 206 472 200 456 C194 440 212 424 206 402 C200 384 150 392 116 386 C94 380 98 360 112 345 C122 330 110 316 90 300 C70 284 62 268 78 256 C98 244 120 236 126 210 C136 160 182 112 256 102 C272 90 268 68 243 56 Z"/>
  <ellipse cx="322" cy="262" rx="132" ry="104" transform="rotate(18 322 262)" fill="#141414"/>
  <path d="M248 214 L292 244 L248 274" fill="none" stroke="${MASCOT}" stroke-width="24" stroke-linecap="round" stroke-linejoin="round"/>
  <rect x="328" y="260" width="66" height="22" rx="11" fill="#f4f1ec"/>
  <path d="M268 312 Q340 346 410 312 Q350 330 268 312 Z" fill="#f4f1ec" stroke="#f4f1ec" stroke-width="10" stroke-linejoin="round"/>
  <rect x="356" y="322" width="22" height="30" rx="9" fill="#f4f1ec"/>
  <rect x="38" y="368" width="48" height="48" rx="12" fill="${MASCOT}"/>
  <rect x="96" y="428" width="32" height="32" rx="9" fill="${MASCOT}" opacity=".8"/>
  <rect x="40" y="440" width="20" height="20" rx="6" fill="${MASCOT}" opacity=".55"/>`;

// ---------------------------------------------------------------- avatar (1024, circle-safe)
// Discord shows avatars as circles: the drawing stays well inside the inscribed circle.
function avatar({ transparent }) {
  const bg = transparent
    ? ''
    : `<defs>
        <radialGradient id="bg" cx="50%" cy="42%" r="70%">
          <stop offset="0" stop-color="#26272a"/><stop offset="1" stop-color="#101112"/>
        </radialGradient>
        <radialGradient id="glow" cx="50%" cy="50%" r="50%">
          <stop offset="0" stop-color="${ACCENT}" stop-opacity=".28"/><stop offset="1" stop-color="${ACCENT}" stop-opacity="0"/>
        </radialGradient>
      </defs>
      <rect width="1024" height="1024" fill="url(#bg)"/>
      <circle cx="512" cy="520" r="430" fill="url(#glow)"/>`;
  return `<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024">
    ${bg}
    <g transform="translate(512 518) scale(1.42) translate(-255 -259)">${MARK}</g>
  </svg>`;
}

// ---------------------------------------------------------------- banner (680x240)
// Discord puts the avatar over the banner's bottom-left corner and its buttons over the top-right
// one: everything that matters sits in the upper band, right of nothing; the avatar shows the mascot.
function banner() {
  const dots = [];
  for (let x = 12; x < 680; x += 20) for (let y = 12; y < 240; y += 20) dots.push(`<circle cx="${x}" cy="${y}" r="1"/>`);
  // Audio packets streaming out to the right, getting smaller and fainter (in the glow).
  const packets = [
    [520, 96, 20, 0.95], [550, 80, 14, 0.8], [568, 112, 12, 0.65], [590, 90, 9, 0.5],
    [606, 118, 7, 0.38], [620, 98, 5, 0.28], [632, 114, 4, 0.2],
  ].map(([x, y, s, o]) => `<rect x="${x}" y="${y}" width="${s}" height="${s}" rx="${s / 4}" fill="${ACCENT}" opacity="${o}"/>`);
  // A quiet level meter along the bottom right, away from the avatar corner.
  const bars = Array.from({ length: 30 }, (_, i) => {
    const h = 8 + Math.round(40 * Math.abs(Math.sin(i * 0.55) * Math.cos(i * 0.21)));
    return `<rect x="${340 + i * 11}" y="${226 - h}" width="5" height="${h}" rx="2.5" fill="${ACCENT}" opacity=".12"/>`;
  });
  return `<svg xmlns="http://www.w3.org/2000/svg" width="680" height="240" viewBox="0 0 680 240">
    <defs>
      <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
        <stop offset="0" stop-color="#1c1d20"/><stop offset="1" stop-color="#0f1011"/>
      </linearGradient>
      <radialGradient id="glow" cx="78%" cy="30%" r="60%">
        <stop offset="0" stop-color="${ACCENT}" stop-opacity=".30"/><stop offset="1" stop-color="${ACCENT}" stop-opacity="0"/>
      </radialGradient>
      <linearGradient id="fade" x1="0" y1="0" x2="0" y2="1">
        <stop offset="0" stop-color="#fff" stop-opacity=".9"/><stop offset="1" stop-color="#fff" stop-opacity="0"/>
      </linearGradient>
      <mask id="dotmask"><rect width="680" height="240" fill="url(#fade)"/></mask>
    </defs>
    <rect width="680" height="240" fill="url(#bg)"/>
    <rect width="680" height="240" fill="url(#glow)"/>
    <g fill="#ffffff" opacity=".07" mask="url(#dotmask)">${dots.join('')}</g>
    ${bars.join('')}
    ${packets.join('')}

    <text x="40" y="58" font-family="Manrope" font-weight="800" font-size="50" letter-spacing="-2.6" fill="#f4f3f0">RezaletLink<tspan fill="${ACCENT}">.</tspan></text>
    <text x="42" y="86" font-family="DM Sans" font-weight="500" font-size="17" fill="#b4b4b6">The Lavalink v4 compatible audio server</text>

    <g font-family="JetBrains Mono" font-weight="500" font-size="12.5">
      <rect x="42" y="98" width="196" height="28" rx="8" fill="#0c0d0e" stroke="#ffffff" stroke-opacity=".09"/>
      <text x="54" y="117" fill="${ACCENT}">❯</text>
      <text x="70" y="117" fill="#e9e8e2">./rezaletlink</text>
      <circle cx="185" cy="112.5" r="3.5" fill="#2fbf2f"/>
      <text x="193" y="117" fill="#2fbf2f">live</text>
    </g>
    <text x="252" y="117" font-family="DM Sans" font-weight="500" font-size="13" fill="#939496">YouTube · Spotify · DAVE</text>
  </svg>`;
}

// ---------------------------------------------------------------- GitHub README banner (1280x400)
// Nothing covers it, so the mascot is big; the facts are the measured ones (website/src/lib/data.ts).
function github() {
  const dots = [];
  for (let x = 16; x < 1280; x += 24) for (let y = 16; y < 400; y += 24) dots.push(`<circle cx="${x}" cy="${y}" r="1.1"/>`);
  const bars = Array.from({ length: 34 }, (_, i) => {
    const h = 14 + Math.round(70 * Math.abs(Math.sin(i * 0.5) * Math.cos(i * 0.19)));
    return `<rect x="${880 + i * 11}" y="${372 - h}" width="5" height="${h}" rx="2.5" fill="${ACCENT}" opacity=".14"/>`;
  });
  const packets = [
    [318, 250, 30, 0.95], [362, 226, 20, 0.8], [392, 270, 16, 0.6], [420, 238, 11, 0.45], [442, 266, 8, 0.32],
  ].map(([x, y, s, o]) => `<rect x="${x}" y="${y}" width="${s}" height="${s}" rx="${s / 4}" fill="${MASCOT}" opacity="${o}"/>`);
  const chip = (x, w, label) =>
    `<g><rect x="${x}" y="262" width="${w}" height="34" rx="9" fill="#141517" stroke="#ffffff" stroke-opacity=".09"/>` +
    `<text x="${x + w / 2}" y="284" text-anchor="middle" font-family="DM Sans" font-weight="500" font-size="14" fill="#c9c8c4">${label}</text></g>`;
  return `<svg xmlns="http://www.w3.org/2000/svg" width="1280" height="400" viewBox="0 0 1280 400">
    <defs>
      <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
        <stop offset="0" stop-color="#1c1d20"/><stop offset="1" stop-color="#0d0e0f"/>
      </linearGradient>
      <radialGradient id="glow" cx="18%" cy="48%" r="38%">
        <stop offset="0" stop-color="${MASCOT}" stop-opacity=".30"/><stop offset="1" stop-color="${MASCOT}" stop-opacity="0"/>
      </radialGradient>
      <radialGradient id="glow2" cx="92%" cy="100%" r="45%">
        <stop offset="0" stop-color="${ACCENT}" stop-opacity=".16"/><stop offset="1" stop-color="${ACCENT}" stop-opacity="0"/>
      </radialGradient>
      <linearGradient id="fade" x1="0" y1="0" x2="1" y2="0">
        <stop offset="0" stop-color="#fff" stop-opacity=".2"/><stop offset=".55" stop-color="#fff" stop-opacity=".9"/><stop offset="1" stop-color="#fff" stop-opacity=".3"/>
      </linearGradient>
      <mask id="dotmask"><rect width="1280" height="400" fill="url(#fade)"/></mask>
    </defs>
    <rect width="1280" height="400" fill="url(#bg)"/>
    <rect width="1280" height="400" fill="url(#glow)"/>
    <rect width="1280" height="400" fill="url(#glow2)"/>
    <g fill="#ffffff" opacity=".06" mask="url(#dotmask)">${dots.join('')}</g>
    ${bars.join('')}
    <g transform="translate(70 62) scale(0.54)">${MARK}</g>
    ${packets.join('')}

    <text x="500" y="128" font-family="Manrope" font-weight="800" font-size="82" letter-spacing="-4" fill="#f4f3f0">RezaletLink<tspan fill="${ACCENT}">.</tspan></text>
    <text x="504" y="172" font-family="DM Sans" font-weight="500" font-size="24" fill="#b4b4b6">The Lavalink v4 compatible audio server, written in Rust</text>

    <g font-family="JetBrains Mono" font-weight="500" font-size="16">
      <rect x="504" y="198" width="300" height="42" rx="10" fill="#0c0d0e" stroke="#ffffff" stroke-opacity=".1"/>
      <text x="522" y="225" fill="${ACCENT}">❯</text>
      <text x="544" y="225" fill="#e9e8e2">./rezaletlink</text>
      <circle cx="728" cy="219.5" r="4.5" fill="#2fbf2f"/>
      <text x="740" y="225" fill="#2fbf2f">ready</text>
    </g>
    ${chip(504, 132, '1/50 the CPU')}
    ${chip(646, 150, '1/5 the memory')}
    ${chip(806, 156, 'YouTube · Spotify')}
    ${chip(972, 118, 'DAVE E2EE')}
    <text x="504" y="330" font-family="DM Sans" font-weight="400" font-size="13" fill="#8f8f93">vs Lavalink 4.2.2 at 1000 players, same machine · AGPL-3.0</text>
  </svg>`;
}

// ---------------------------------------------------------------- share card (Open Graph, 1200x630)
// One per language (website/public/brand/rezaletlink/og/og-<lang>.png). The numbers are the
// measured ones (website/src/lib/data.ts: headline). Lines are broken by hand: SVG does not wrap.
// A headline line is a list of pieces; [text] is drawn in the accent colour.
const OG = {
  en: {
    head: [[['Lighter'], ' audio'], ['for Discord bots.']],
    sub: 'A Lavalink v4 compatible audio server, written in Rust',
    stats: ['less CPU', 'less memory', 'single file'],
    note: 'vs Lavalink 4.2.2 · 1000 players · same machine',
  },
  tr: {
    head: [['Discord botları için'], [['daha hafif'], ' ses.']],
    sub: 'Rust ile yazılmış, Lavalink v4 uyumlu ses sunucusu',
    stats: ['daha az CPU', 'daha az bellek', 'tek dosya'],
    note: "Lavalink 4.2.2'ye göre · 1000 oynatıcı · aynı makine",
  },
  es: {
    head: [['Audio ', ['más ligero']], ['para bots de Discord.']],
    sub: 'Servidor de audio compatible con Lavalink v4, escrito en Rust',
    stats: ['menos CPU', 'menos memoria', 'un solo archivo'],
    note: 'frente a Lavalink 4.2.2 · 1000 reproductores · misma máquina',
  },
  pt: {
    head: [['Áudio ', ['mais leve']], ['para bots do Discord.']],
    sub: 'Servidor de áudio compatível com Lavalink v4, escrito em Rust',
    stats: ['menos CPU', 'menos memória', 'um único arquivo'],
    note: 'vs. Lavalink 4.2.2 · 1000 players · mesma máquina',
  },
  de: {
    head: [[['Leichteres'], ' Audio'], ['für Discord-Bots.']],
    sub: 'Lavalink-v4-kompatibler Audioserver, geschrieben in Rust',
    stats: ['weniger CPU', 'weniger Speicher', 'eine einzige Datei'],
    note: 'ggü. Lavalink 4.2.2 · 1000 Player · gleiche Maschine',
  },
  fr: {
    head: [['Un audio ', ['plus léger']], ['pour les bots Discord.']],
    sub: 'Serveur audio compatible Lavalink v4, écrit en Rust',
    stats: ['moins de CPU', 'moins de mémoire', 'un seul fichier'],
    note: 'face à Lavalink 4.2.2 · 1000 lecteurs · même machine',
  },
};
const esc = (t) => t.replace(/&/g, '&amp;').replace(/</g, '&lt;');

function og(lang) {
  const c = OG[lang];
  const dots = [];
  for (let x = 18; x < 1200; x += 26) for (let y = 18; y < 630; y += 26) dots.push(`<circle cx="${x}" cy="${y}" r="1.2"/>`);
  const bars = Array.from({ length: 30 }, (_, i) => {
    const h = 16 + Math.round(92 * Math.abs(Math.sin(i * 0.5) * Math.cos(i * 0.19)));
    return `<rect x="${800 + i * 12}" y="${598 - h}" width="6" height="${h}" rx="3" fill="${ACCENT}" opacity=".13"/>`;
  });
  const packets = [
    [800, 372, 34, 0.95], [758, 384, 22, 0.75], [772, 420, 16, 0.55], [738, 410, 11, 0.4],
  ].map(([x, y, s, o]) => `<rect x="${x}" y="${y}" width="${s}" height="${s}" rx="${s / 4}" fill="${MASCOT}" opacity="${o}"/>`);
  const line = (pieces, y) =>
    `<text x="70" y="${y}" font-family="Manrope" font-weight="800" font-size="62" letter-spacing="-2.6" fill="#f4f3f0">` +
    pieces.map((p) => (Array.isArray(p) ? `<tspan fill="${ACCENT}">${esc(p[0])}</tspan>` : esc(p))).join('') +
    '</text>';
  const tile = (x, value, unit, label) =>
    `<g><rect x="${x}" y="396" width="208" height="104" rx="16" fill="#141517" stroke="#ffffff" stroke-opacity=".09"/>` +
    `<text x="${x + 22}" y="446" font-family="Manrope" font-weight="800" font-size="40" letter-spacing="-1.5" fill="#f4f3f0">${value}<tspan fill="${ACCENT}" font-size="${unit === '×' ? 40 : 24}">${unit === '×' ? unit : ' ' + unit}</tspan></text>` +
    `<text x="${x + 22}" y="478" font-family="DM Sans" font-weight="500" font-size="17" fill="#a3a4a7">${esc(label)}</text></g>`;
  return `<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="630" viewBox="0 0 1200 630">
    <defs>
      <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
        <stop offset="0" stop-color="#1c1d20"/><stop offset="1" stop-color="#0d0e0f"/>
      </linearGradient>
      <radialGradient id="glow" cx="82%" cy="44%" r="42%">
        <stop offset="0" stop-color="${MASCOT}" stop-opacity=".34"/><stop offset="1" stop-color="${MASCOT}" stop-opacity="0"/>
      </radialGradient>
      <linearGradient id="fade" x1="0" y1="0" x2="1" y2="0">
        <stop offset="0" stop-color="#fff" stop-opacity=".25"/><stop offset="1" stop-color="#fff" stop-opacity=".95"/>
      </linearGradient>
      <mask id="dotmask"><rect width="1200" height="630" fill="url(#fade)"/></mask>
    </defs>
    <rect width="1200" height="630" fill="url(#bg)"/>
    <rect width="1200" height="630" fill="url(#glow)"/>
    <g fill="#ffffff" opacity=".06" mask="url(#dotmask)">${dots.join('')}</g>
    ${bars.join('')}
    <rect x="0" y="0" width="1200" height="6" fill="${ACCENT}"/>

    <g transform="translate(64 52) scale(0.125)">${MARK}</g>
    <text x="138" y="97" font-family="Manrope" font-weight="800" font-size="38" letter-spacing="-1.8" fill="#f4f3f0">rezaletlink<tspan fill="${ACCENT}">.</tspan></text>

    ${line(c.head[0], 226)}
    ${line(c.head[1], 298)}
    <text x="72" y="350" font-family="DM Sans" font-weight="500" font-size="23" fill="#b4b4b6">${esc(c.sub)}</text>

    ${tile(70, '58', '×', c.stats[0])}
    ${tile(294, '5.4', '×', c.stats[1])}
    ${tile(518, '12–17', 'MB', c.stats[2])}
    <text x="72" y="532" font-family="DM Sans" font-weight="400" font-size="15" fill="#85888b">${esc(c.note)}</text>

    <g font-family="JetBrains Mono" font-weight="500" font-size="18">
      <text x="72" y="584" fill="${ACCENT}">rezaletlink.com</text>
      <text x="250" y="584" fill="#85888b">· YouTube · Spotify · DAVE · AGPL-3.0</text>
    </g>

    ${packets.join('')}
    <g transform="translate(812 118) scale(0.7)">${MARK}</g>
  </svg>`;
}

function render(svg, file, width) {
  const r = new Resvg(svg, {
    fitTo: { mode: 'width', value: width },
    font: { fontFiles: fonts, loadSystemFonts: false, defaultFontFamily: 'DM Sans' },
  });
  writeFileSync(join(OUT, file), r.render().asPng());
  console.log('wrote', file);
}

writeFileSync(join(OUT, 'avatar.svg'), avatar({ transparent: false }));
writeFileSync(join(OUT, 'banner.svg'), banner());
render(avatar({ transparent: false }), 'avatar-1024.png', 1024);
render(avatar({ transparent: false }), 'avatar-512.png', 512);
render(avatar({ transparent: true }), 'avatar-transparent-1024.png', 1024);
render(banner(), 'banner-680x240.png', 680);
render(banner(), 'banner-1360x480.png', 1360);

// Share cards, one per language, next to the Discord images' folder.
const OG_OUT = join(OUT, '..', 'og');
mkdirSync(OG_OUT, { recursive: true });
for (const lang of Object.keys(OG)) {
  const r = new Resvg(og(lang), { fitTo: { mode: 'width', value: 1200 }, font: { fontFiles: fonts, loadSystemFonts: false, defaultFontFamily: 'DM Sans' } });
  writeFileSync(join(OG_OUT, `og-${lang}.png`), r.render().asPng());
  console.log('wrote', `og/og-${lang}.png`);
}

// The repository's README banner: written to the second argument (the repository's .github/).
const GH = process.argv[3];
if (GH) {
  mkdirSync(GH, { recursive: true });
  const r = new Resvg(github(), { fitTo: { mode: 'width', value: 2560 }, font: { fontFiles: fonts, loadSystemFonts: false, defaultFontFamily: 'DM Sans' } });
  writeFileSync(join(GH, 'readme-banner.png'), r.render().asPng());
  console.log('wrote', join(GH, 'readme-banner.png'));
}
