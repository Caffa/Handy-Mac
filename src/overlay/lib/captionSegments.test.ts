import assert from "node:assert/strict";
import {
  assignCaptionKeys,
  buildCaptionSegments,
  buildCaptionSegmentsFromWords,
  computeCaptionGrowRequest,
  computeCaptionWordCap,
  EMERGENCY_MAX_DISPLAY_WORDS,
  filterStreamingText,
  shouldGrowCaptionPanel,
  sliceCaptionTail,
} from "./captionSegments";

// Basic split: committed words final, tentative words hot, spaces attach to
// the preceding word.
{
  const segments = buildCaptionSegments("hello world", "how are");
  assert.deepEqual(
    segments.map((s) => [s.text, s.isTentative, s.spaceAfter, s.isToken]),
    [
      ["hello", false, " ", false],
      ["world", false, " ", false],
      ["how", true, " ", false],
      ["are", true, "", false],
    ],
  );
}

// Display invariant: the joined segment text is byte-identical to the legacy
// string path's output for the same combined text.
{
  const inputs: [string, string][] = [
    ["hello world", "how are"],
    ["", "um hello there"],
    ["so", "like this"],
    ["okay hello", "world"],
    ["okay", "yeah"],
    ["hello [[Char - Alice|Alice]]", "wave"],
    ["okay [[Note A]] and", "[[Char - Bob|Bob]]"],
    ["你好", "世界"],
    ["今日は", "いい天気"],
    ["안녕하세요", "반갑습니다"],
    ["hello", ""],
    ["", "hello"],
  ];
  for (const [committed, tentative] of inputs) {
    const segments = buildCaptionSegments(committed, tentative);
    const combined = [committed.trim(), tentative.trim()]
      .filter(Boolean)
      .join(" ");
    assert.equal(
      segments.map((s) => s.text + s.spaceAfter).join(""),
      filterStreamingText(combined),
      `invariant failed for committed=${JSON.stringify(committed)}, tentative=${JSON.stringify(tentative)}`,
    );
  }
}

// Append-only growth: extending committed keeps the old committed segments
// deep-identical (stable keys — no re-animation), keeps the word sequence,
// and flips words that land from tentative to final. The final segment's
// spaceAfter legitimately grows from "" to " " once more words follow it,
// exactly as in the legacy string path.
{
  const before = buildCaptionSegments("hello world", "how are");
  const after = buildCaptionSegments("hello world how", "are you");
  assert.equal(after.length, 5);
  assert.deepEqual(after.slice(0, 2), before.slice(0, 2));
  assert.deepEqual(
    after.slice(0, before.length).map((s) => s.text),
    before.map((s) => s.text),
  );
  assert.deepEqual(
    after.map((s) => [s.text, s.isTentative]),
    [
      ["hello", false],
      ["world", false],
      ["how", false],
      ["are", true],
      ["you", true],
    ],
  );
}

// A multi-word alias token ([[Char - Alice|Alice]]) is one isToken segment,
// never split by the word splitter.
{
  const segments = buildCaptionSegments("hello [[Char - Alice|Alice]]", "wave");
  const tokenSegments = segments.filter((s) => s.isToken);
  assert.equal(tokenSegments.length, 1);
  assert.equal(tokenSegments[0].text, "Alice");
  assert.equal(tokenSegments[0].isTentative, false);
  assert.deepEqual(
    segments.map((s) => s.text),
    ["hello", "Alice", "wave"],
  );
}

// A token in the tentative suffix is also one segment, still tentative.
{
  const segments = buildCaptionSegments(
    "okay [[Note A]] and",
    "[[Char - Bob|Bob]]",
  );
  assert.deepEqual(
    segments.map((s) => [s.text, s.isToken, s.isTentative]),
    [
      ["Note A", true, false],
      ["and", false, false],
      ["Bob", true, true],
    ],
  );
}

// Chinese: Han characters split per character with zero injected spaces —
// only the committed/tentative joining space remains.
{
  const segments = buildCaptionSegments("你好", "世界");
  assert.deepEqual(
    segments.map((s) => [s.text, s.isTentative, s.spaceAfter]),
    [
      ["你", false, ""],
      ["好", false, " "],
      ["世", true, ""],
      ["界", true, ""],
    ],
  );
}

// Japanese: kana and kanji both split per character.
{
  const segments = buildCaptionSegments("今日は", "いい天気");
  assert.equal(segments.length, 7);
  assert.deepEqual(
    segments.map((s) => s.isTentative),
    [false, false, false, true, true, true, true],
  );
  assert.equal(segments[2].text, "は");
  assert.equal(segments[6].text, "気");
}

// Korean: Hangul is not in the per-character ranges, so space-separated
// word units are kept whole.
{
  const segments = buildCaptionSegments("안녕하세요", "반갑습니다");
  assert.deepEqual(
    segments.map((s) => [s.text, s.isTentative, s.spaceAfter]),
    [
      ["안녕하세요", false, " "],
      ["반갑습니다", true, ""],
    ],
  );
}

// Leading filler word dropped from the committed prefix: the boundary count
// shifts so the word after the filler is committed, the rest tentative.
{
  const segments = buildCaptionSegments("okay hello", "world");
  assert.deepEqual(
    segments.map((s) => [s.text, s.isTentative]),
    [
      ["hello", false],
      ["world", true],
    ],
  );
}

// Filler continuation pair ("so like ...") drops two head words: everything
// that survives stays tentative because the committed count bottoms out.
{
  const segments = buildCaptionSegments("so", "like this");
  assert.deepEqual(
    segments.map((s) => [s.text, s.isTentative]),
    [["this", true]],
  );
}

// Single filler word input yields no segments.
{
  assert.deepEqual(buildCaptionSegments("okay", ""), []);
  assert.deepEqual(buildCaptionSegments("", "um"), []);
  assert.deepEqual(buildCaptionSegments("okay", "yeah"), []);
}

// Empty inputs: both empty → []; one side empty → all segments from the
// other side with the right tentative flag.
{
  assert.deepEqual(buildCaptionSegments("", ""), []);
  assert.deepEqual(
    buildCaptionSegments("hello", "").map((s) => [s.text, s.isTentative]),
    [["hello", false]],
  );
  assert.deepEqual(
    buildCaptionSegments("", "hello").map((s) => [s.text, s.isTentative]),
    [["hello", true]],
  );
}

// Tentative shrink: the function is stateless, so a shorter tentative than
// the previous event still splits correctly.
{
  const longer = buildCaptionSegments("hello", "how are you");
  assert.equal(longer.length, 4);
  const shorter = buildCaptionSegments("hello", "how");
  assert.equal(shorter.length, 2);
  assert.deepEqual(
    shorter.map((s) => [s.text, s.isTentative]),
    [
      ["hello", false],
      ["how", true],
    ],
  );
}

// Word-timing path (sherpa engine): one word per segment, tentative flags
// preserved from the payload, single spaces between words, startMs/endMs
// carried through.
{
  const segments = buildCaptionSegmentsFromWords([
    { text: "hello", start_ms: 100, end_ms: 300, tentative: false },
    { text: "world", start_ms: 300, end_ms: 700, tentative: false },
    { text: "how", start_ms: 700, end_ms: 900, tentative: true },
    { text: "are", start_ms: 900, end_ms: null, tentative: true },
  ]);
  assert.deepEqual(
    segments.map((s) => [
      s.text,
      s.isTentative,
      s.spaceAfter,
      s.isToken,
      s.startMs,
      s.endMs,
    ]),
    [
      ["hello", false, " ", false, 100, 300],
      ["world", false, " ", false, 300, 700],
      ["how", true, " ", false, 700, 900],
      ["are", true, "", false, 900, undefined],
    ],
  );
}

// Word-path join invariant: concatenation reproduces the backend's
// committed + " " + tentative single-spaced string.
{
  const words = [
    { text: "Ask", start_ms: 0, end_ms: 320, tentative: false },
    { text: "not.", start_ms: 320, end_ms: 500, tentative: false },
    { text: "what", start_ms: 500, end_ms: null, tentative: true },
  ];
  const segments = buildCaptionSegmentsFromWords(words);
  assert.equal(
    segments.map((s) => s.text + s.spaceAfter).join(""),
    "Ask not. what",
  );
}

// Word-path edge cases: empty array yields no segments; a single word gets
// no trailing space and an undefined end.
{
  assert.deepEqual(buildCaptionSegmentsFromWords([]), []);
  const [single] = buildCaptionSegmentsFromWords([
    { text: "one", start_ms: 40, end_ms: null, tentative: true },
  ]);
  assert.deepEqual(
    {
      text: single.text,
      spaceAfter: single.spaceAfter,
      isTentative: single.isTentative,
      endMs: single.endMs,
    },
    { text: "one", spaceAfter: "", isTentative: true, endMs: undefined },
  );
}

// ── assignCaptionKeys (content keys for revised captions) ──

/** Words-path segments straight from the sherpa payload shape. */
const fromWords = (words: Array<[string, boolean]>) =>
  assignCaptionKeys(buildCaptionSegmentsFromWords(
    words.map(([text, tentative]) => ({
      text,
      start_ms: 0,
      end_ms: null,
      tentative,
    })),
  ));

// Keys are content-based: `t|c:<normalized text>#<occurrence>`.
{
  const segments = fromWords([
    ["hello", false],
    ["world", false],
    ["how", true],
  ]);
  assert.deepEqual(
    segments.map((s) => s.key),
    ["c:hello#0", "c:world#0", "t:how#0"],
  );
}

// Stable across committed append: the new committed word gains its key,
// the remaining words' keys do not change.
{
  const before = fromWords([
    ["hello", false],
    ["world", false],
    ["how", true],
  ]);
  const after = fromWords([
    ["hello", false],
    ["world", false],
    ["how", false],
    ["are", true],
  ]);
  assert.equal(after.length, 4);
  assert.deepEqual(after.slice(0, 2).map((s) => s.key), before.slice(0, 2).map((s) => s.key));
  assert.equal(after[2].key, "c:how#0", "tentative→committed flip changes the prefix (remount, cool once)");
  assert.equal(before[2].key, "t:how#0");
}

// A backend revision of a committed word's text changes exactly that
// word's key (remount → cool once); neighbours keep theirs.
{
  const before = fromWords([
    ["steady", false],
    ["growth", true],
  ]);
  const after = fromWords([
    ["stedy", false],
    ["growth", true],
  ]);
  assert.deepEqual(
    after.map((s) => s.key),
    ["c:stedy#0", before[1].key],
  );
}

// Mid-sequence delete/insert with distinct texts: survivors keep keys.
{
  const unchanged = fromWords([
    ["alpha", false],
    ["beta", true],
    ["gamma", true],
  ]);
  const less = fromWords([
    ["alpha", false],
    ["gamma", true],
  ]);
  const more = fromWords([
    ["alpha", false],
    ["delta", true],
    ["beta", true],
    ["gamma", true],
  ]);
  assert.deepEqual(
    less.map((s) => s.key),
    ["c:alpha#0", unchanged[2].key],
    "deleting beta leaves gamma's key untouched",
  );
  assert.deepEqual(
    more.map((s) => s.key),
    ["c:alpha#0", "t:delta#0", "t:beta#0", "t:gamma#0"],
    "inserting delta leaves the later words' keys untouched",
  );
}

// Duplicates get distinct keys via the occurrence counter.
{
  const segments = fromWords([
    ["the", false],
    ["the", true],
  ]);
  assert.deepEqual(
    segments.map((s) => s.key),
    ["c:the#0", "t:the#1"],
  );
}

// spaceAfter is not part of the key: a word gaining a following word (its
// spaceAfter "" → " ") keeps its key.
{
  const before = fromWords([["hello", true]]);
  const after = fromWords([
    ["hello", true],
    ["world", true],
  ]);
  assert.equal(before[0].key, "t:hello#0");
  assert.equal(after[0].key, before[0].key);
  assert.equal(before[0].spaceAfter, "");
  assert.equal(after[0].spaceAfter, " ");
}

// Join invariant over a simulated revised payload: keys never alter the
// rendered text.
{
  const words = [
    { text: "Steady,", start_ms: 0, end_ms: 320, tentative: false },
    { text: "hand", start_ms: 320, end_ms: 700, tentative: false },
    { text: "growth", start_ms: 700, end_ms: null, tentative: true },
  ];
  const segments = assignCaptionKeys(buildCaptionSegmentsFromWords(words));
  assert.equal(
    segments.map((s) => s.text + s.spaceAfter).join(""),
    "Steady, hand growth",
  );
  // Punctuation/case jitter does not re-animate: "Steady," vs "steady,".
  const revised = assignCaptionKeys(
    buildCaptionSegmentsFromWords([
      { text: "steady,", start_ms: 0, end_ms: 320, tentative: false },
      { text: "hand", start_ms: 320, end_ms: 700, tentative: false },
      { text: "growth", start_ms: 700, end_ms: null, tentative: true },
    ]),
  );
  assert.equal(revised[0].key, segments[0].key);
  assert.equal(revised[1].key, segments[1].key);
}

// ── sliceCaptionTail (display tail cap) ──

// Keeps the LAST N segments and preserves their keys: the cap only scrolls
// old words out of view, visible words are untouched (no re-key, no
// re-animation). Uses an explicit 60-word limit — the default is now the
// emergency bound (500); the practical cap is height-derived.
{
  const wordList = Array.from(
    { length: 70 },
    (_, i) => [`w${i}`, i >= 60] as [string, boolean],
  );
  const segments = fromWords(wordList);
  const tail = sliceCaptionTail(segments, 60);
  assert.equal(tail.length, 60);
  assert.deepEqual(
    tail.map((s) => s.text),
    segments.slice(segments.length - 60).map((s) => s.text),
  );
  assert.deepEqual(
    tail.map((s) => s.key),
    segments.slice(segments.length - 60).map((s) => s.key),
  );
}

// Below the cap: the same array is returned untouched (default = the
// emergency bound, far above any real recording).
{
  const segments = fromWords([
    ["hello", false],
    ["world", true],
  ]);
  assert.equal(sliceCaptionTail(segments), segments);
  assert.deepEqual(sliceCaptionTail([]), []);
  assert.equal(EMERGENCY_MAX_DISPLAY_WORDS, 500);
}

// A custom cap slices to exactly the last N.
{
  const segments = fromWords([
    ["a", false],
    ["b", false],
    ["c", true],
  ]);
  assert.deepEqual(
    sliceCaptionTail(segments, 2).map((s) => s.text),
    ["b", "c"],
  );
}

// ── computeCaptionWordCap (height-derived word cap) ──

// At the old fixed canvas (280px window, scale 1) the formula lands at 84
// words — same order as the historical 60-word cap, slightly roomier.
{
  assert.equal(computeCaptionWordCap(280, 1), 84);
}

// Tiny/negative viewport: the floor is 12 words — a minimum slice keeps
// recent speech visible no matter how small the panel reports.
{
  assert.equal(computeCaptionWordCap(90, 1), 12);
  assert.equal(computeCaptionWordCap(0, 1), 12);
  assert.equal(computeCaptionWordCap(-100, 1), 12);
}

// Huge viewport: clamped to the emergency renderer/memory bound.
{
  assert.equal(computeCaptionWordCap(50000, 1), EMERGENCY_MAX_DISPLAY_WORDS);
}

// Scale invariance: a 2x-scaled viewport of 560 is the same physical
// panel as 280 at 1x — same line count, same cap.
{
  assert.equal(computeCaptionWordCap(560, 2), computeCaptionWordCap(280, 1));
}

// ── filler regression: growing committed never strips new heads ──
// Mirrors the backend seam fixtures (fallback_captions_tests.rs fixtures 2
// and 3). Pre-seam, each sliding window re-emitted its own head, so the
// filler filter ate a fresh mid-recording head on every event; with the
// seam's monotonic committed prefix, combined always starts at the
// recording's true head, so the filter can only strip the opening filler,
// once.

// Fixture 2 (stable slide): committed grows by append; every event's full
// display survives the filter unchanged.
{
  const events: [string, string][] = [
    ["A B", "C D E F G H X Y"],
    ["A B C D", "E F G H X Y Z"],
    ["A B C D E F", "G H X Y Z W"],
  ];
  for (const [committed, tentative] of events) {
    const combined = `${committed} ${tentative}`;
    assert.equal(
      filterStreamingText(combined),
      combined,
      `growing committed must not strip mid-recording words: ${combined}`,
    );
  }
}

// The only strippable head is the recording's OPENING filler — "Okay so…"
// is stripped while it leads, and a word that survived one event is never
// eaten by a later event.
{
  assert.equal(
    filterStreamingText("okay so the meeting starts"),
    "the meeting starts",
  );
  assert.equal(
    filterStreamingText("okay so the meeting starts now"),
    "the meeting starts now",
  );
  assert.equal(filterStreamingText("the meeting starts"), "the meeting starts");
  assert.equal(
    filterStreamingText("starts now okay"),
    "starts now okay",
    "mid-stream filler is never stripped",
  );
}

// Fixture 3 (wobble): a garbage window-edge token never enters committed
// (the seam drops it at the alignment), so it can never reach the filter
// at all.
{
  const committed = "A B";
  const tentative = "C D E F G H X";
  const combined = `${committed} ${tentative}`;
  assert.equal(filterStreamingText(combined), combined);
}

// ── computeCaptionGrowRequest (overlay grow request) ──
// Slack 40: the request exceeds the old (slack-32) values by 8·s.
{
  assert.equal(computeCaptionGrowRequest(300, 1, 80), 420);
  assert.equal(computeCaptionGrowRequest(300, 1, 292), 632);
  assert.equal(computeCaptionGrowRequest(300, 2, 80), 540);
}

// ── shouldGrowCaptionPanel (grow trigger gate, box-height baseline) ──
{
  const lineStep = 25.2; // 18 × 1.4 at scale 1
  // No growth: equal heights never trigger.
  assert.equal(shouldGrowCaptionPanel(300, 300, lineStep), false);
  // Sub-line growth: below one caption line step, no trigger.
  assert.equal(
    shouldGrowCaptionPanel(300 + lineStep - 0.1, 300, lineStep),
    false,
  );
  // Exactly one caption line of growth triggers. (Base 100 keeps the
  // float arithmetic exact: 125.2 − 100 ≥ 25.2.)
  assert.equal(shouldGrowCaptionPanel(100 + lineStep, 100, lineStep), true);
  // Shrinkage is ignored (growth-only).
  assert.equal(shouldGrowCaptionPanel(280, 300, lineStep), false);
  // First measurement from zero (fresh baseline): one line triggers.
  assert.equal(shouldGrowCaptionPanel(lineStep, 0, lineStep), true);
}

console.log("captionSegments: all assertions passed");
