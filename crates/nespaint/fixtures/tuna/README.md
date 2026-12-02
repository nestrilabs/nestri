# The Tuna fixture

`Tuna.png` is a 2× screenshot (1584×1652 px, 144 dpi, transparent background
with the window shadows baked in) of the macOS launcher nesktop's pane is
modelled on. It is the reference `tests/tuna.rs` renders against.

Every number below comes from `measure.py Tuna.png`. Pixels are the
reference's; points are pixels ÷ 2.

## Shapes

| element | px | pt | corner |
|---|---|---|---|
| three-pane row | 127..1457 × 127..593 | 63.5, 63.5, 665 × 233 | superellipse r=133 px n=3.6 (0.67 px RMS; a circle misses by 2.43) |
| tile 1 | 159..561 × 159..561 | 79.5, 79.5, 201 × 201 | superellipse r=70.5 px n=3.0 (0.91 px; circle 2.77) |
| tile 2 | 591..993 × 159..561 | 295.5, 79.5, 201 × 201 | as tile 1 |
| focus ring (tile 3) | 1022..1426 × 158..562, 4 px | 511, 79, 202 × 202, 2 pt | circle r=48.5 px |
| caret | 1070..1074 × 212..248 | 535, 106, 2 × 18 | |
| thumbnail | 264..456 × 234..426 | 132, 117, 96 × 96 | ~3 pt |
| play button | 723..860 × 261..398 | 361.5, 130.5, 68.5 ⌀ | circle |
| `⌘↩` keycap | 902..972 × 504..545 | outline only, 0.5 pt | pill |
| result list | 381..1203 × 624..1524 | 190.5, 312, 411 × 450 | circle r=23 px |
| list header rule | y 692..694 | 1 pt | |
| sort/shortcut pill | 1053..1179 × 637..679 | outline only, 0.5 pt | pill |

## Colour (8-bit sRGB, as captured)

| | value |
|---|---|
| row fill | 28–30; brighter within ~20 px of the top and bottom edges (43 at the rim) |
| row rim | about two pixels: dark outer, translucent light inner, brightest at the top (183) |
| tile fill | 56 (tile 1), 58 (tile 2) |
| tile stroke | 1 px, 132 top and bottom, 89 at the sides |
| focus ring | rgb(123, 71, 130) |
| caret | rgb(154, 85, 163) |
| play button | 101; triangle 235 |
| result list | 32–34 at the top-left, 27 at the right, a step to 22 in the bottom third; faint purple at the right edge |
| header rule | 51 |

## Shadows

A blurred box, `alpha = peak · ½ · erfc((d + offset) / σ√2)`, fits every side
to under 0.4 of an 8-bit step:

| | σ | down | side inset | peak α |
|---|---|---|---|---|
| row | 32 px (16 pt) | 18 px (9 pt) | 2 px | 62/255 |
| list | 34 px (17 pt) | 18 px (9 pt) | 2 px | 48/255 |

## Text

Set in Geist, which is ours to ship, where the reference uses SF Pro, which is
not. Sizes are fitted to the reference's cap heights (Geist's cap is 0.71 em):
captions 13.5 pt semibold, the list header 10.5 pt, the placeholder 17.5 pt.
The test holds each line's ink box to the reference's: top and bottom within
2 px, anchor within 3 px, width within 8%. Widths land 0.995–1.03×.

## Masked from the pixel comparison, and counted

Text (held by ink box instead, above), the glyphs (`⌘↩`, trophy, `^O`, the
text-cursor icon), the play triangle (a path), and the thumbnail's contents
(an image of text).

## Residuals, 2026-09-25

Mean 0.87 8-bit steps, p50 0, 0.375% of compared pixels off by more than 16,
on RADV RENOIR. The rims are three half-point rings each, translucent, with
the sides coloured apart from the top and bottom — taken from edge profiles
averaged along each side. What is left:

1. **The list's interior** carries macOS vibrancy: a blur of whatever sat
   behind the window when it was captured. No gradient reproduces it and none
   should; it is 1–3 steps over a large area, and most of the mean.
2. **An inner glow** along the row's top and bottom rims, 10–20 px deep.
3. **The shadows' bottom corners** are a little bright.
