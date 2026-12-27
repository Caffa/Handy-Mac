# Map: /Users/caffae/Local-Projects-2026/Handy-Fork/stable-handy

> Dream-maintained, single writer: ai-dreaming. Updated 2026-12-21 (ses_d67f66a4effeOGA67tz4tgf5Lr, ses_d684bc161ffeceeTT03Qq6JGLC, ses_d67f3c6deffegdzX9PNzCqvJLF; prior: ses_d71d890afffeTpl3r0kvHBtiZD, ses_d8780548effe9XOR79rX6YsZKl 12-15; earlier: ses_d9680e302ffeGDPI6eNhOqWWDZ continued 12-13, ses_d9a5157e6ffeswh7TeYOBI1yDa, ses_d9a4db3fcffeOTAoQuLNpuPiqb, ses_d9febe5f6ffeV4BLwKgPZeGt34, ses_da1c0fb81ffemAURo61EpecAYB 2026-12-11; ses_daacf9ceaffeGrMHa66A6t3fnR, ses_dab2e5135ffeZcIIHvHjsUGMyF, ses_db0af1f1fffepBHe2DdD5mE2Ey, ses_dae48f2afffe52KOWtSqH0J2Of 2026-12-08)

## Checkpoint

- 2026-12-21 20:59 SGT (ses_d67f66a4effeOGA67tz4tgf5Lr, "Mini-sync upstream + merge to main"): NEW BUILD INSTALLED AND RUNNING — built with the 0.6.0 engine (bundle 0.13.3), binary mtime Dec 21 20:58, two processes (main + engine_supervisor worker), all 9 build-reinstall stages clean (graceful quit, Rapidmg DMG install, stable-DR re-sign, icon cache reset, relaunch). AWAITING HER SMOKE TEST: in Handy's model picker choose a newer Parakeet (`parakeet-tdt-0.6b-v3` or `multitalker-parakeet-streaming-0.6b-v1`), dictate 1-2 sentences; first model load downloads from Hugging Face — that transcription is the runtime proof of the 0.6.0 engine end-to-end. Build log showed only pre-existing warnings (CFRelease clash, dead-code, block v0.1.6 future-incompat).
- 2026-12-21 16:53 SGT (ses_d684bc161ffeceeTT03Qq6JGLC): "slow transcription/paste" incident root-caused to an orphaned `magick compare -subimage-search` from another agent session (origin: Content/github-bakery-kitchen-guide ~14:00) — NOT Handy. New machine rules committed `10745be` (RULES.md Process Cleanup section + Memory/decision_shell-timeout-process-cleanup.md); attribution stops at project level (session DB hash couldn't map to a session id); rules are instructions-only, no enforcement hook yet.
- 2026-12-21 20:32 SGT (ses_d67f3c6deffegdzX9PNzCqvJLF, content lives in fork-guardian): stable-handy's fork triage was upgraded: forks.tsv row fixed to `Handy-Fork/stable-handy` with Discord-channel mapping; detection anchor `state/stable-handy.sha` = da0efb5e (audited upstream tip) with `.path` sidecar; the 322-commit backlog stays governed by UPSTREAM_SYNC.md — only upstream commits after 2026-12-21's tip get triaged, first run Mon 2026-12-28 12:00 SGT.
- 2026-12-19 (ses_d71d890afffeTpl3r0kvHBtiZD): [superseded for the generalization part] script generalized into shared `build-deploy-conventions` skill (commits `6206a3c` + `4e159ab`); unverified leftovers from that session: skill-description trigger eval, stage-3 5-min timeout + `pkill -9` escalation wall-clock.
- 2026-12-15 session (ses_d8780548effe9XOR79rX6YsZKl) fully closed; AWAITING HER TEST since then: cancel → re-record flow (fix `bc5b2b83`, `1438b818` on `sync/upstream-2026-12`).

- 2026-12-19 (ses_d71d890afffeTpl3r0kvHBtiZD): no Handy code changes — session used this repo only as the gold-standard source. Generalized `scripts/build-reinstall.sh` (489 lines) into the shared `build-deploy-conventions` skill in `~/.opencode` (commits `6206a3c` + `4e159ab`, pushed) with a copyable template at `~/.opencode/skills/build-deploy-conventions/templates/build-reinstall.sh`. Deep review found and fixed 3 blockers in v1 (default config failed end-to-end; blank `INSTALL_NAME` would `rm -rf ~/Applications`; failed relaunch died silently post-install), all runtime-verified incl. a decoy-process kill. Unverified: skill-description trigger eval, stage-3 5-min timeout + `pkill -9` escalation wall-clock. Diff critique.work/v/7f90ce54316e1f40f946304ba7d5dac6. Offered next step: run skill-manager trigger eval.
- 2026-12-15 (ses_d8780548effe9XOR79rX6YsZKl): builder session FULLY CLOSED — fix pushed (`bc5b2b83`, `1438b818` on `sync/upstream-2026-12`), reviews passed, app installed and current, docs + blueprint updated. AWAITING HER TEST: cancel → re-record flow. (Exact fix content not visible from bounded reads — check commit log before follow-up work.) Untracked `research/live-captions-max-height-no-autoscroll-investigation.md` noted.
- 2026-12-13 15:53 SGT (ses_d9680e302ffeGDPI6eNhOqWWDZ): NEW BUILD INSTALLED + auto-launched, contains the live-captions scroll-at-max-height fix (2026-12-12 fix on `sync/upstream-2026-12`; frontend built with `live-captions-scroll` + `transcription-preview-scroll`; app installed 15:53:47). HER QA still owed (as of last Map read 2026-12-19): needs 400+ words to hit screen limit — normal dictation Top, Bottom position, router mode long prompt. No recorded result yet.
- Upstream sync cycle (ses_db0bcaa23ffeqTnLOl7ZknQQtA, 2026-12-07): P6 outcome unknown at last record — check git log before resuming; next is P7.

## Verified facts

- Voice-insert final paste fix (2026-12-12, ses_d9a4db3fcffeOTAoQuLNpuPiqb): commits `46e816d4` (word-end snap for ASCII runs, ≤16 chars; CJK/URL keep raw index) + `1c7d0a8d` (`word_granularity` in `tile_timed_rows`) + `8d8309e2` (unspaced-script rows gated off the flag per deep-review REQUEST-CHANGES). Root cause: mid-span interpolation on "…selling?" → "…se [[Link]] lling?". 980 lib tests. Pushed to origin/sync/upstream-2026-12; NOT runtime-verified.
- Voice-insert position fix (ses_d9febe5f6ffeV4BLwKgPZeGt34, 2026-12-11): commit `b8d0d4f7` — press anchor `stream_anchor_ms` in raw 16 kHz stream clock, `StreamWordTiming` cached in registry `DisplayBase`, `splice_display_with_words` in `voice_insert/live_placement.rs`; 968 lib tests; analytic + deep review APPROVE; NOT runtime-verified at last record.
- Caption panel grow trigger baseline fix (ses_da1c0fb81ffemAURo61EpecAYB, 2026-12-10): commit `f21ab31a`, 5 execution-verified tests, analytic PASS.
- LIVE-CAPTIONS WAVE on `sync/upstream-2026-12` (2026-12-08): Zipformer removed, Parakeet real-word timestamps, Telegram-style caption effects, bottom-cutoff fix re-applied — all pushed.
- Alfred paste fix root cause: Alfred popup = UIElement window, NSWorkspace never frontmost; resolve via AX focused app; 1.5s grace (ses_db062155fffexrT0B04wka9B9v).
- tinyasr is GPL-3.0-or-later (accepted for private fork); her model is `dkaraush/tinyasr-en-ru-uk` (ses_db0adc89effehqXM2iM7PlhqT6, ses_db0af1f1fffepBHe2DdD5mE2Ey).
- Runtime log `~/Library/Logs/com.pais.handy/handy.log`; trace flags `[SEAM]`, `[TINYASR-PROF]`, `D4-TRACE`; debug Cmd+Shift+D (ses_e02e9e083ffeNfc7XQA6e5UvmC).
- Splice tidy 2026-12-04 (ses_dbf87b6ffffeFeoyIbhjnEbVlP): sentence boundaries survive wiki-link endings; pre-existing `noise_suppression.rs` doctest failure still red.
- Open user action since 2026-11-23: add Exact-Replacements row correction "Zettelkasten" (ses_df8b79dd8ffea3tfJKjKwlKsAT).

## Rules & conventions

- Build/reinstall is AUTOMATIC after app changes per her 2026-12-06 instruction (`Memory/decision_handy-auto-build-reinstall.md`); as of 2026-12-19 the generalized convention + template live in `~/.opencode/skills/build-deploy-conventions/` (ses_d71d890afffeTpl3r0kvHBtiZD).
- Consult `RECURRING_BUGS_CHECKLIST.md` + `learning-log.md` before debugging; search research/README.md for overlay/click-block symptoms (ses_dd404e504ffez8ku7XHqTPh558, ses_e02e9e083ffeNfc7XQA6e5UvmC).
- Back up settings_store.json and quit Handy before editing the store (ses_e02e9e083ffeNfc7XQA6e5UvmC).
- Concurrent sessions share this repo: stage only own files, re-verify file state before each edit, never `git add .` (ses_db0bcaa23ffeqTnLOl7ZknQQtA, ses_db0adc89effehqXM2iM7PlhqT6).
- Upstream-sync commits: one atomic fork commit per upstream commit; commit messages end with the Discord thread URL (ses_db0bcaa23ffeqTnLOl7ZknQQtA).

## Lessons

- Post-reinstall build verification: binary mtime + `pgrep` count is the proof; `mdls kMDItemVersion` can return null right after reinstall (Spotlight hasn't indexed) — cosmetic, use the DMG name/bundle (ses_d67f66a4effeOGA67tz4tgf5Lr, 2026-12-21).
- "The machine got slow" ≠ app bug: check `ps` + `uptime` for an orphan first (2 minutes) before hunting code (ses_d684bc161ffeceeTT03Qq6JGLC, 2026-12-21).
- Upstream syncs clobber fork fixes: a "returned" bug after a sync means re-apply, not re-diagnose (ses_dab2e5135ffeZcIIHvHjsUGMyF, 2026-12-08).
- Batch-only models need a committed-prefix seam; NSWorkspace is blind to UIElement popups (ses_db09c43f7ffePLnlqVDA8vaIpC, ses_db062155fffexrT0B04wka9B9v).
- A blueprint-keeper auto-push can silently resolve pending user decisions — check remote state first (ses_db0adc89effehqXM2iM7PlhqT6).
- Live-captions placement: wall-clock anchors drift up to ~2s vs engine word-timing clock — anchor in the engine's audio-sample clock (ses_d9febe5f6ffeV4BLwKgPZeGt34, 2026-12-11).
- Generalizing a beloved script into a skill: extract invariants vs machine-specific mechanics (Rapidmg/DMG/stable-DR resign are examples, not conventions); keep the skill lean, ship the template as a separate copyable file (ses_d71d890afffeTpl3r0kvHBtiZD, 2026-12-19).
