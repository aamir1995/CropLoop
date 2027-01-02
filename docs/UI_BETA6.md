# UI — beta.6 (0.2.0-beta.6)

Beta.5 hardware test fixes. Encoding is toolbar-only: after Stop
the toolbar strip shows progress and Cancel and nothing else
opens (beta.5 also expanded a large "Making your GIF" panel
duplicating the strip). When the GIF is ready a compact result
card grows from the toolbar (preview, size first, Copy GIF,
Open folder, Make smaller, Record again, Delete, Done); Esc
collapses it and keeps the take.

Make smaller offers two honest choices with estimated size
ranges and dimensions, then **Make copy**: "A bit smaller, same
quality look" (same dimensions, motion a little less smooth)
and "Half the dimensions, much smaller" (labelled with the
halved size, only while the result stays readable, never
halved twice). The copy is a new file beside the original
(`-smaller` / `-half`); the original is always kept, and the
copy becomes the shown result only when it is actually
smaller. Neither choice goes below the readable-quality floor
(change thresholds and palette caps in docs/ENCODER.md).

The Small preset is full-resolution gentle compression
(beta.5's half-resolution Small read as unusable on hardware);
its cost is smoothness, not resolution, and the quality menu
says so. The while-recording size estimate is a range
(`~1.2–2.4 MB`), because content moves the spool-to-GIF ratio
several-fold and a single figure promised precision it did
not have.
