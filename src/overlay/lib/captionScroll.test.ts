import assert from "node:assert/strict";
import {
  CAPTION_BOX_BORDER_PX,
  CAPTION_BOX_EDGE_MARGIN_PX,
  computeCaptionScrollMaxHeightPx,
  isScrolledNearBottom,
  isScrollOverflowing,
  resolveCaptionBoxReservePx,
  SCROLL_PIN_THRESHOLD_PX,
} from "./captionScroll";
import { computeCaptionGrowRequest } from "./captionSegments";

// Reserve selection: top-anchored layout reserves the box's window-relative
// top offset; bottom-anchored reserves the pill region + gap below the box.
{
  assert.equal(resolveCaptionBoxReservePx(false), 80);
  assert.equal(resolveCaptionBoxReservePx(true), 292);
}

// Max scrollport height at the screen clamp: viewport − reserve·s −
// edge margin·s − border. (1034px window at 1x: 944px top / 732px bottom.)
{
  assert.equal(computeCaptionScrollMaxHeightPx(1034, 1, 80), 944);
  assert.equal(computeCaptionScrollMaxHeightPx(1034, 1, 292), 732);
  // The bottom reserve can exceed the whole initial window — never negative.
  assert.equal(computeCaptionScrollMaxHeightPx(280, 1, 292), 0);
  // 2x scale: reserve and margin scale with it, the border does not.
  assert.equal(computeCaptionScrollMaxHeightPx(2068, 2, 80), 1890);
}

// Under-clamp invariant: whatever the box measures while still growing
// under the screen clamp, the grow request fed back as the viewport always
// leaves the scrollport room for the measured box PLUS one incoming caption
// line (18·1.4·s px) — scrolling must never engage while the panel is
// still growing. Post-grow headroom is 40·s slack − 8·s margin − 2 border
// = 32·s − 2 px, more than the 25.2·s line step at every supported scale
// (s ≥ 0.75), so an intermediate line wrap can neither flash the
// .overflowing fade nor jitter the bottom pin before the grow lands.
{
  for (const measured of [40, 100, 300, 600]) {
    for (const scale of [0.75, 1, 1.5, 2]) {
      for (const reserve of [80, 292]) {
        const request = computeCaptionGrowRequest(measured, scale, reserve);
        const maxHeight = computeCaptionScrollMaxHeightPx(
          request,
          scale,
          reserve,
        );
        const oneLine = 18 * 1.4 * scale;
        assert.ok(
          maxHeight >= measured + oneLine,
          `scrollport ${maxHeight}px must fit measured box ${measured}px ` +
            `+ one line (${oneLine}px) (scale=${scale}, reserve=${reserve})`,
        );
      }
    }
  }
}

// Overflow detection with the 1px sub-pixel jitter allowance.
{
  assert.equal(isScrollOverflowing(100, 100), false);
  assert.equal(
    isScrollOverflowing(101, 100),
    false,
    "1px jitter is not overflow",
  );
  assert.equal(isScrollOverflowing(102, 100), true);
  assert.equal(isScrollOverflowing(40, 0), true);
}

// Bottom-pin test: within SCROLL_PIN_THRESHOLD_PX of the bottom counts as
// pinned; past it the user has scrolled up to read older text. A
// non-overflowing port is always pinned (the distance goes negative).
{
  assert.equal(isScrolledNearBottom(500, 300, 200), true, "exactly at bottom");
  assert.equal(
    isScrolledNearBottom(500, 284, 200),
    true,
    "exactly at the threshold",
  );
  assert.equal(
    isScrolledNearBottom(500, 283, 200),
    false,
    "1px past the threshold unpins",
  );
  assert.equal(
    isScrolledNearBottom(150, 0, 200),
    true,
    "no overflow → always pinned",
  );
  // Custom threshold: 0 pins only exactly at the bottom.
  assert.equal(isScrolledNearBottom(500, 300, 200, 0), true);
  assert.equal(isScrolledNearBottom(500, 299, 200, 0), false);
}

// Constants shared between the TS math and the CSS fallbacks (CSS cannot
// import TS — this pins the pairing the styles rely on).
{
  assert.equal(CAPTION_BOX_EDGE_MARGIN_PX, 8);
  assert.equal(CAPTION_BOX_BORDER_PX, 2);
  assert.equal(SCROLL_PIN_THRESHOLD_PX, 16);
}

console.log("captionScroll: all assertions passed");
