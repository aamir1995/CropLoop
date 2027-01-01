> Superseded in part by 0.2.0-beta.5: encoding progress and result card reworked, click highlights added. See docs/UI_BETA5.md.

# UI shell — expanded toolbar (0.2.0-beta.4)

Beta.4 keeps the beta.3 dotted rectangle and floating toolbar
(Region / Window / Full screen, delayed start, live seconds on
toolbar and rectangle) and changes what happens after Stop and
on the gear button.

## Expanded panel

Result and gear no longer open a separate window. A borderless
panel the same width as the toolbar expands in place from the
toolbar row, growing upward (downward near the top edge), with a
short height animation. Esc or the collapse button collapses it
back to the compact toolbar. Unsaved-take guards are unchanged:
collapsing never discards a take, and during encoding the panel
stays expanded so progress and Cancel remain visible.

Implementation: the panel is the existing lazy webview, attached
and anchored to the toolbar rather than embedded inside the
native toolbar window. Embedding a webview in the native toolbar
would put the capture path and size/RAM budgets at risk; the
attached panel keeps the same budgets (created on demand,
destroyed on collapse, no new dependencies). Known limits: it
follows toolbar drags at drag end, square corners, and can cover
a toast strip while expanded.

## Fixes from the beta.3 hardware test

- No bluish outline: the toolbar edge is neutral, strengthened
  only while focused.
- Delayed start: deadline-driven countdown; a stuck
  "Recording in 3..." morph settles instead of sticking.
- Ghosting: Sharp redraws every changed pixel; Balanced/Small
  thresholds lowered (see docs/ENCODER.md for size cost).
- Frame rates: 5/10/12/15/20/24/30 fps, default 10, with
  large-file warnings at 20/24/30. Note encoder caps still
  thin Balanced above 15 fps and Small above 10 fps; full-rate
  24/30 reaches the GIF under Sharp.
