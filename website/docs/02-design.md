# 02, Design

The current design, December 2026. It replaces every earlier direction (see `13-decision-log.md`).

## The idea

The homepage is a poster: VUOOM, drawn in one stroke weight, with six small live screens inside the
letters. Each screen is a colour world with one line of type and one moving picture. It shares its
colours and its red dot with the launch film.

| Scene | Colour | Line |
|---|---|---|
| Record | red `#E8283F` | Press record. |
| Zoom | blue `#1A6FF0` | Click. It zooms. |
| Pointer | coal `#2A2A33` | Shaky hand. Smooth pointer. |
| Voice | mint `#9CE8BF` | Hiss out. Captions in. |
| Cut | yellow `#FFC72E` | Cut the boring bits. |
| Export | coral `#FF7A55` | Ducks under 10 MB. |

Everything else is ink `#111114`, paper `#F3F3F5` and the red of the record light. Type is Geist, 600,
set tight. One line per idea.

## Where things are

- `src/take/journey.ts`: the homepage. `src/take/solo.ts`: one scene on its own, for feature pages.
- `src/take/scenes/`: the six scenes. Each draws itself in window pixels at any size.
- `src/take/word.ts`: the wordmark. It is elastic: give it a box and it fills it.
- `src/take/palette.ts` and `src/styles/tokens.css`: every colour.
- `src/components/Film.astro`: the launch film, in the page and full screen.

## Motion

Comfort comes first. An earlier version flew a camera between the scenes and made people dizzy.

- The browser does the scrolling. Scenes are sticky sections that slide over each other like cards.
- No full-screen zooms, no motion blur, nothing that keeps moving after the visitor stops.
- Jumping between far-apart scenes cross-fades. It never races through what is in between.
- Springs settle without bouncing the page. Loops live inside a scene, not in the page around it.
- With reduced motion, scenes are stills and nothing runs in the background.

## Words

Plain and short. "Pointer", not cursor. No em dashes. Only features that ship: the size limit is for
GIF and WebP, not MP4.
