import assert from "node:assert/strict";
import {
  assignCaptionKeys,
  buildCaptionSegments,
  buildCaptionSegmentsFromWords,
  captionSegmentsFromText,
  filterStreamingText,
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

// ── captionSegmentsFromText (partial-transcription fallback path) ──

// Raw text with a multi-word alias token: brackets stripped, one isToken
// span, alias applied, every word committed.
{
  const segments = captionSegmentsFromText(
    "hello [[Char - Alice|Alice]] world",
  );
  assert.deepEqual(
    segments.map((s) => [s.text, s.isToken, s.isTentative, s.spaceAfter]),
    [
      ["hello", false, false, " "],
      ["Alice", true, false, " "],
      ["world", false, false, ""],
    ],
  );
  assert.equal(
    segments.map((s) => s.text + s.spaceAfter).join(""),
    "hello Alice world",
  );
}

// Leading filler stripped from raw text: the surviving token keeps its
// token styling (this is what the pre-filtered-text contract lost).
{
  const segments = captionSegmentsFromText(
    "okay [[Note A]] and [[Char - Bob|Bob]]",
  );
  assert.deepEqual(
    segments.map((s) => [s.text, s.isToken, s.isTentative]),
    [
      ["Note A", true, false],
      ["and", false, false],
      ["Bob", true, false],
    ],
  );
}

// Regression: the joined segment text stays byte-identical to the legacy
// string path for the same raw input (true by construction now, but cheap
// to guard).
{
  const inputs = [
    "hello [[Char - Alice|Alice]] world",
    "okay [[Note A]] and [[Char - Bob|Bob]]",
    "um hello there",
    "one  two",
    "okay",
    "",
  ];
  for (const text of inputs) {
    const segments = captionSegmentsFromText(text);
    assert.equal(
      segments.map((s) => s.text + s.spaceAfter).join(""),
      filterStreamingText(text),
      `invariant failed for text=${JSON.stringify(text)}`,
    );
  }
}

// Plain text passes through with attached spaces (whole runs preserved);
// empty text yields nothing.
{
  const segments = captionSegmentsFromText("one  two");
  assert.deepEqual(
    segments.map((s) => s.text + s.spaceAfter),
    ["one  ", "two"],
  );
  assert.deepEqual(captionSegmentsFromText(""), []);
}

// Content-based keys: a re-emitted prefix keeps stable keys, so only new
// words mount/animate (the fallback used to remount every span per
// partial — all words re-cooled, the line flickered).
{
  const first = captionSegmentsFromText("hello there world");
  const second = captionSegmentsFromText("hello there world again");
  assert.deepEqual(
    first.map((s) => s.key),
    ["p:hello#0", "p:there#0", "p:world#0"],
  );
  assert.deepEqual(
    second.map((s) => s.key),
    ["p:hello#0", "p:there#0", "p:world#0", "p:again#0"],
  );
  // Repeated words get occurrence ordinals, so both instances stay
  // distinct and stable.
  const repeats = captionSegmentsFromText("copy copy copy");
  assert.deepEqual(
    repeats.map((s) => s.key),
    ["p:copy#0", "p:copy#1", "p:copy#2"],
  );
}

// Changed middle word: only the changed word re-keys; the unchanged prefix
// AND tail keep their keys (occurrence ordinals only shift when the changed
// word duplicates a later word's text).
{
  const before = captionSegmentsFromText("the quick brown fox");
  const after = captionSegmentsFromText("the slow brown fox");
  assert.deepEqual(
    before.map((s) => s.key),
    ["p:the#0", "p:quick#0", "p:brown#0", "p:fox#0"],
  );
  assert.deepEqual(
    after.map((s) => s.key),
    ["p:the#0", "p:slow#0", "p:brown#0", "p:fox#0"],
  );
  assert.equal(before[0].key, after[0].key);
  assert.notEqual(before[1].key, after[1].key);
  assert.equal(before[2].key, after[2].key);
  assert.equal(before[3].key, after[3].key);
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

console.log("captionSegments: all assertions passed");
