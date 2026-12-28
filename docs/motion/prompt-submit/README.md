# Prompt-submit recording replay

This README animation is a uniformly sped-up excerpt of the supplied
`Pixel Good case.mp4`, not a redraw. The recording holds two CLI panes side
by side, each about 80 terminal columns wide. At README size a full-width
pair would render each glyph too small to read, so the pipeline crops each
pane to its **left half** (about 40 columns) and puts the two crops side by
side, and the README shows the pair across the **full column width**
(`width="1000"`). Nothing is lost vertically; the right-hand columns of each
pane are not in the crop. Each pane's title and status lines are kept; no
annotations are added. The excerpt starts at 8.000s (after the shared prompt
is submitted) and runs through the source's 126.125s end at 6× speed
(19.6875s), followed by a 1.5s hold on the actual final frame so the
completed right-hand answer is visible. At 15fps the resulting loop is
21.2s. The source is already compressed video; CRF 10 preserves a
high-quality intermediate, and the WebP encoding is lossless from those
generated frames. This is not a lossless re-encode of the original recording
and makes no token-saving or benchmark claim.

## Why the timing was retired

On 2026-12-28 we removed the elapsed times from the README and claims
registry. This was one recorded pair. Its first frame identifies Codex
0.162.1, GPT-5.6-Terra (medium, fast) and `requests-3`. The matching
[question record](../../../eval/brief-gate/prompts-multirepo.jsonl)
(`mr-013`) pins Requests at `611c6162cbc4ac2020a2f91c7cfa4f3abf9bbb60`.

> give me the lay of the land here, what are the main modules and how do they fit together

The cropped recording cannot verify the checked-out revision or Pixel
binary. The question record supplies a replay target, but the original
session configuration and uncropped traces are unavailable here.
No new timed trial was run. The available Codex CLI (0.179.0) offered
no dollar limit for the replay. The visible clocks apply only to this clip.

## Rebuild the animation

From the repository root, pass the original recording path and a local MP4
destination, then extract the cropped 800×1000 frames and encode the README
asset:

```bash
rtk bun docs/motion/prompt-submit/render-recording.ts \
  "/path/to/Pixel Good case.mp4" \
  /tmp/pixel-recorded-replay/pixel-cli-recorded-replay.mp4
rtk mkdir -p /tmp/pixel-recorded-replay/frames
rtk ffmpeg -loglevel error -y -i /tmp/pixel-recorded-replay/pixel-cli-recorded-replay.mp4 \
  -vf "fps=15" \
  /tmp/pixel-recorded-replay/frames/%04d.png
rtk img2webp -loop 0 -lossless -m 6 -d 67 \
  /tmp/pixel-recorded-replay/frames/*.png \
  -o docs/examples/pixel-prompt-submit-comparison.webp
```

The MP4 is a local preview; only the lossless WebP belongs in the root README.
Each pane's crop is half its width, so the lossless WebP is smaller than the
full-width pair (about 12.9 MB against 16.3 MB) while the glyphs render about
twice as large.
