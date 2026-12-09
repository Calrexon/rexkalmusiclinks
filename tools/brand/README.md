# Brand images

`npm install && npm run render` writes the RezaletLink bot's Discord images to
`website/public/brand/rezaletlink/discord/`:

| File | Use |
|---|---|
| `avatar-1024.png`, `avatar-512.png` | Bot avatar / app icon. Drawn inside the circle Discord crops to. |
| `avatar-transparent-1024.png` | The mark alone, transparent background. |
| `banner-680x240.png`, `banner-1360x480.png` | Profile banner (17:6). Discord lays the avatar over the bottom-left corner, so that corner is left empty. Upload the 1360×480 one for sharp displays. |
| `../og/og-<lang>.png` | Share card (Open Graph, 1200×630), one per site language; the site picks the page's language (`website/src/lib/seo.ts`). |

The drawings are SVG in `render.mjs` (fonts: Manrope, DM Sans, JetBrains Mono, the website's);
`avatar.svg` and `banner.svg` are written next to the PNGs.
