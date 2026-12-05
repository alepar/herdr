# Predictive Echo v2 for Agent Input Boxes

Status: Design ready for implementation
Base branch: `fix/mosh-review-findings` (`faecf06d`, which builds on `fix/mosh-predict-rearm` `0679020a` and includes finding 3's literal-echo reveal rule `7f7fde52`)
Target modules: `src/mosh/predict.rs` (+ `src/mosh/predict/*`), `src/mosh/outage.rs`, `src/mosh/server_hooks.rs`
Fork diff budget: 0 new upstream hook lines for Steps 1–5 (27/30); +1 upstream hook line for Step 6 / OSC 7502 (28/30)

---

## 1. Goal & Scope

Over a 100–500 ms RTT link, typing into a coding agent's prompt box should feel local. Today's Phase 4 predictor (`src/mosh/predict.rs`) models only printable characters appended at a visible hardware cursor and stops at the pane's right edge. Backspace, Left/Right arrows, line wrapping inside an agent's composer, and `pi`'s software reverse-video cursor all fall back to full-RTT lag or break the prediction epoch.

This design extends Herdr's rule-based, frame-oriented predictive echo across four capabilities selected by the user — with **no neural model** and **no hardcoded per-agent UI profiles**:

1. **Backspace and Left/Right arrows** (plus single-row mid-line insertion/deletion) without breaking the active prediction epoch.
2. **Stricter reveal rule** (refining `mosh-review-fixes` commit `7f7fde52` after `tns`), ensuring hidden epochs reveal only on genuine literal echo with the cursor positioned behind the confirmed run.
3. **Profile-free input-box detector & soft-wrap predictor** operating directly on `PaneSurfaceFrame` cells (`symbol`, `fg`, `bg`, `modifier`), paired with 1-wrap self-calibration and `pi` software-cursor detection.
4. **Optional OSC 7502 application hints** (`sacheendra/pi-editor-hints` v1 wire format), bridged from the server's PTY byte stream to the client over `EndpointControl` for cooperating agents.

Plain shells (`bash`, `zsh`, `fish`) and unrecognized TUIs continue to work safely: single-row printable + Backspace + Left/Right prediction with conservative prompt clamping and zero speculative wrapping.

### Coordination with In-Flight Work

- **`fix/mosh-predict-rearm` (`0679020a`)**: A no-ack timeout stalls the endpoint until any `EchoAck` arrives and doubles `timeout_floor` up to 8 s instead of disabling prediction for the connection generation. All new state preserves this stall/re-arm contract.
- **`fix/mosh-review-findings` (`7f7fde52`, owned by `mosh-review-fixes` / `snSGXREStuXH`, accepted by `snSG5z5XYhiW`)**: Already implements the base literal-echo reveal fix (`Prediction.unchanged`, `earns_credit`, `MASK = "*"`) for review finding 3. This design bases directly on `fix/mosh-review-findings` so finding 3 is implemented once; Step 3 below extends `earns_credit` for Backspace/arrows, multi-mask glyphs, exact cursor-behind-run matching, and software cursors without colliding with `mosh-review-fixes`.

---

## 2. Empirical Evidence: All Six Coding Agents + Plain Shell

All six target agents plus `bash` were observed live on 2026-12-04 inside a real Herdr `0.9.5` pane (`52 × 157` main screen, `52 × 158` alternate screen when Herdr hides the 1-column scrollbar) using `herdr pane read --source visible --format text`, `--format ansi`, and a transparent PTY byte tee capturing raw escape sequences (`DECTCEM`, `AltScreen`, `SyncOut`, `KittyKB`, `OSCs`, cursor moves). Zero prompts were submitted to any LLM; every agent was exercised through identical stages: idle, short input (`hello world`), multi-line wrap (~190 chars with spaces), end-of-line Backspace ×3, Left ×4 + mid-line insert `'Z'` + Right ×2, and Backspace unwrap back to row 1.

**Agents observed: 6 of 6 (`claude`, `codex`, `agy`, `pi`, `opencode`, `hermes`) + `bash`. Unobserved: 0.**

| Agent & Version | Screen | Box Framing (Cells) | Prompt & Row-0 Left Col | Cont. Row Left Col | Wrap Right Col & Width | Wrap Mode | Growth Direction | Hardware Cursor (`?25h/l`) | Software Cursor | Placeholder (Idle) | SyncOut (`?2026`) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| **Claude Code** `2.1.337` | Main | Top & bottom full-width `─` rules (`fg: rgb(136,136,136)`), no side borders | `❯\u{00A0}` (U+276F + NBSP) → col `2` | col `2` (`"  "`) | `pane_w` (`157`, content `155`) | **Word** | Down (scrolls up at bottom) | Visible (`?25h`, hidden only inside `?2026` redraw) | None | None in logged-out probe; dim placeholder in active sessions | Yes |
| **Codex CLI** `0.172.0` | **Alt** (`?1049h`) | **No border glyphs.** Full-width tinted bg band (`bg: rgb(55,54,52)`) vs default `bg: 0` | Bold `› ` (U+203A + space) → col `2` | col `2` (`"  "`) | `pane_w` (`157`, content `155`) | **Word** | **Up** (bottom-pinned above 2-row footer) | Visible (`?25h`) | None | Dim (`SGR 2`) `"Ask Codex to do anything"` | Yes |
| **agy** `1.5.25` | Main | Top & bottom full-width `─` rules (`fg: color 8`), no side borders | Colored `> ` → col `2` | col `2` (`"  "`) | `pane_w` (`157`, content `155`) | **Word** | Down (scrolls up at bottom) | Visible (`?25h`, stays visible throughout) | None | Grey (`38;5;8`) `"Auto mode: edits & safe commands..."` | Yes |
| **pi** `1.7.0` | **Alt** (`?1049h`) | Top & bottom full-width `─` rules (`fg: rgb(122,107,96)`), no side borders | None (`paddingX = 0`) → col `0` | col `0` | `pane_w` (`158`, content `158`) | **Word** | **Up** (bottom-pinned above 2-row footer) | **Hidden (`?25l`)**, still positioned on edit cell for IME | **1-cell `Modifier::REVERSED` (`\x1b[7m`)** at edit cell | None | Yes |
| **opencode** `1.18.1` | **Alt** (`?1049h`) | Centered tinted card (`bg: rgb(30,30,30)` vs canvas `rgb(10,10,10)`), left heavy bar `┃` (col 42), bottom shadow `╹▀▀▀...`, internal blank spacer + model footer inside card | None (2-space left pad inside card) → `card_left + 2` (col `45`) | `card_left + 2` (col `45`) | `card_right - 2` (col `115`, width **`70`**) | **Word** | Centered on welcome screen (shifts both edges); **Up** in chat | Visible (`?25h`) | None | Grey (`rgb(128,128,128)`) `"Ask anything..."` | Yes |
| **Hermes** `v0.23.3` | Main | Top & bottom full-width `─` rules (`fg: color 102`), no side borders | `❯ ` (U+276F + ASCII space) → col `2` | **col `0`** (no indent) | `pane_w` (`157`, first row `155`, cont `157`) | **Char** | Down (scrolls up at bottom) | Visible (`?25h`) | None | Italic grey (`SGR 3;38;5;136`) `"Set a reminder..."` | No |
| **bash** (plain shell) | Main | None | Variable PS1 ending `$ ` → col `31` | col `0` | `pane_w` (`157`) | **Char** | Down (scrolls up at bottom) | Visible (`?25h`) | None | None | No |

### Key Empirical Findings That Shape the Architecture

1. **Zero of the six agents draw a 4-sided `╭─╮│╰─╯` box.** Four (`claude`, `agy`, `pi`, `hermes`) frame the input with top/bottom horizontal `─` rules and no side borders; two (`codex`, `opencode`) have no top horizontal rule at all and frame the input via a **distinct background-color region** (`cell.bg != canvas_bg`). Therefore the detector must recognize both horizontal-rule bands and background-colored bands/cards (plus 4-sided boxes as a natural subcase of horizontal rules).
2. **Three of the six agents (`codex`, `pi`, `opencode`) run on the alternate screen (`?1049h`).** Prediction must *not* be disabled on `alternate_screen_active == true`; safety comes from the epoch/reveal rules and field detector, not from rejecting alt-screen.
3. **`pi` hides the hardware cursor (`?25l`) and draws a 1-cell `Modifier::REVERSED` software cursor.** Crucially, `src/server/headless/retained_surface.rs:174-181` still forwards `CursorState { x, y, visible: false, shape }` to the client, and `pi-tui` leaves the hidden hardware cursor on the exact `(x, y)` of the reversed cell on every frame (verified across all 19 sync frames in `pi.raw`). Today's `predict.rs:446` filters on `cursor.visible`, scoring 0% on `pi`. Correlating `cursor.visible == false` with a unique 1-grapheme `Modifier::REVERSED` cell at `(cursor.x, cursor.y)` inside a detected input box (on a non-scrolled pane) supports `pi` with zero agent-specific code and zero risk of firing on full-row menu highlights.
4. **Visually identical single-row boxes wrap differently.** On row 1, `claude`, `agy`, and `hermes` all look identical (`─` rule / `❯ ` or `> ` / `─` rule), yet `claude`/`agy` word-wrap with `cont_left = 2` while `hermes` character-wraps with `cont_left = 0`. Hardcoding per-agent profiles would break whenever an agent tweaks its chrome; instead, a **profile-free 1-wrap `WrapCalibration`** defaults to word-wrap inside a framed box (immediately right for 5 of 6 agents: `claude`, `codex`, `agy`, `pi`, `opencode`) and calibrates `(wrap_mode, cont_left, wrap_right, growth_dir)` from the first confirmed `H → H+1` row transition (so `hermes` self-corrects after a single wrap and predicts every subsequent wrap accurately).
5. **Bottom-pinned boxes grow upward.** `codex`, `pi`, in-session `opencode`, and main-screen agents once their transcript reaches the bottom row all keep the bottom border fixed and shift row 1 *up* by 1 when wrapping. Growth direction is inferred geometrically from whether the footer below the box is pinned to `inner_rect.bottom()`, and confirmed/refined by `WrapCalibration`.
6. **Mid-line insertion works identically across all 6 agents and `bash`.** Every agent inserted `'Z'` at the cursor and shifted the trailing characters on that row right by 1 cell.
7. **Placeholder text disappears wholesale on key 1.** In `codex`, `agy`, `opencode`, and `hermes`, an empty box holds dim/italic/grey placeholder text to the right of `first_row_left`. Treating placeholder-styled cells at `first_row_left` as empty logical content prevents ugly partial overwrite (`> huto mode...`) and prevents mid-line shift logic from shifting placeholder text right.
8. **Prompt whitespace includes NBSP (`\u{00A0}`).** Claude Code renders `❯\u{00A0}` rather than `❯ ` (ASCII 0x20). Prompt-prefix detection must accept both `' '` and `'\u{00A0}'`.

---

## 3. High-Level Object-Oriented Design

### 3.1 Module Layout & Upstream Footprint

All prediction code stays under `src/mosh/`, mounted as `#[path]` children of `src/mosh/outage.rs` (via `src/mosh/predict.rs`). No new `mod` lines are added to upstream files.

```
src/mosh/
├── outage.rs                # Facade: links observe/tap/paint/blocks_fast_path;
│                            # paints cells (with bg/modifier overrides) AND cursor-only moves;
│                            # routes x-mosh.editor-hint.v1 (Step 6).
├── server_hooks.rs          # EchoTracker (unchanged for Steps 1–5);
│                            # adds Osc7502ServerBridge + x-mosh.editor-hint.v1 emission (Step 6).
├── predict.rs               # Public facade: Predictor, EchoAck, PredictMode, PaintCell,
│                            # PaintOutput, Judgment, EndpointState, PaneState, InputClass.
└── predict/
    ├── field.rs             # InputField, FieldGeometry, FramingKind, WrapMode, GrowthDir,
    │                        # CursorSource, EffectiveCursor, FieldDetector, WrapCalibration.
    ├── model.rs             # EditBuffer (virtual row snapshot), Checkpoint, PredictedOp,
    │                        # ExpectedCell, EpochTracker, WithdrawalBreaker.
    ├── judge.rs             # Judge: ack settlement, coalesced-prefix matching,
    │                        # stricter reveal credit, early cursor-jump invalidation,
    │                        # confirmed wrap calibration observer.
    ├── hint.rs              # Osc7502Hint, HintDecoder, PaneHintState (Step 6).
    └── trace.rs             # TraceRecorder (opt-in JSONL keystroke + bounded frame log).
```

**Upstream hook budget:**
- **Steps 1–5**: **0 new upstream hook lines** (stays at 27/30).
- **Step 6 (OSC 7502)**: **+1 upstream hook line** in `src/pane/terminal.rs:1406` (beside `core.decscusr_tracker.observe(bytes)`) to scan raw PTY bytes for OSC 7502 and anchor them to the terminal cursor. Total: **28/30**, zero `libghostty-vt` Zig/C patches, zero frozen wire-contract changes.

### 3.2 Collaboration Diagram

```mermaid
flowchart LR
    subgraph ClientHooks["Existing Client Hooks (outage.rs)"]
        Tap["tap(events, surface)"]
        Observe["observe(link / ack / hint)"]
        Paint["paint(frame, surface)"]
    end

    subgraph PredictCore["Pure Prediction Engine (src/mosh/predict*)"]
        Predictor["Predictor\n(endpoint/gen/pane routing)"]
        Classifier["classify(event) -> InputClass"]
        Detector["FieldDetector\n(Hint / RuleBox / BgCard / Unframed)"]
        Calib["WrapCalibration\n(per-pane learned wrap params)"]
        Buffer["EditBuffer + Checkpoints\n(virtual rows & op FIFO)"]
        Epochs["EpochTracker +\nWithdrawalBreaker"]
        Judge["Judge\n(coalesced match & reveal credit)"]
        Hints["HintDecoder +\nPaneHintState"]
        Trace["TraceRecorder\n(opt-in JSONL)"]
    end

    Tap --> Predictor
    Observe --> Predictor
    Paint --> Predictor

    Predictor --> Classifier
    Predictor --> Hints
    Predictor --> Detector
    Calib --> Detector
    Hints --> Detector
    Classifier --> Buffer
    Detector --> Buffer
    Buffer --> Epochs
    Paint --> Judge
    Judge --> Buffer
    Judge --> Epochs
    Judge --> Calib
    Predictor -.opt-in.-> Trace
```

### 3.3 Core Types & Responsibilities

| Type | Module | Responsibility | Does Not Own |
|---|---|---|---|
| `Predictor` | `predict.rs` | Endpoint/generation lifecycle, `PredictMode` gating, stall/re-arm timeout (`0679020a`), routing `tap`/`paint`/`on_link`/`on_echo_ack`/`on_editor_hint`. | Transport, painting into `FrameData`, raw PTY I/O. |
| `FieldDetector` | `predict/field.rs` | Pure, stateless inspection of `(PaneSurfaceFrame, pane, EffectiveCursor, Option<&Osc7502Hint>, &WrapCalibration) -> InputField`. Resolves `EffectiveCursor` (hardware or verified `pi` software reversed cursor). | Storing history across frames or mutating cells. |
| `InputField` | `predict/field.rs` | Immutable snapshot of the active input region for one confirmed frame: `framing: FramingKind`, `content_top..=content_bottom`, `first_row_left`, `cont_left`, `wrap_right`, `wrap_mode`, `growth_dir`, `fill_bg`, `left_chrome`, `bottom_chrome_rows`, `placeholder_active`. | Editing operations or epoch visibility. |
| `WrapCalibration` | `predict/field.rs` | Per-pane learned overrides (`wrap_mode`, `cont_left`, `wrap_right`, `growth_dir`) updated whenever `Judge` observes a confirmed `H → H+1` box growth. Resets on resize or `FramingKind` change. | Speculative predictions. |
| `EditBuffer` | `predict/model.rs` | Bounded copy of the active field's rows (plus shifted chrome rows on wrap), current predicted cursor, `epoch_origin_x`, and `VecDeque<Checkpoint>` (cap 64). Applies `Printable`, `Backspace`, `Left`, `Right` and produces `PaintOutput` (cells + cursor). | Judging against server frames. |
| `EpochTracker` | `predict/model.rs` | Tracks current `epoch: u64`, `hidden_epochs: HashSet<u64>`, and `WithdrawalBreaker` (4 visible withdrawals in 10 s → 15 s per-pane cooldown). | Cell positions or box geometry. |
| `Judge` | `predict/judge.rs` | Compares `PaneSurfaceFrame` against pending `Checkpoint`s when `surface_revision >= ack.surface_revision`; handles coalesced multi-key renders, stricter reveal credit, early cursor-jump invalidation, and feeds confirmed wrap transitions to `WrapCalibration`. | Painting or key classification. |
| `HintDecoder` | `predict/hint.rs` | Parses `OSC 7502` v1 `k=v:...` payloads, decodes base64 UTF-8 `pre`/`post`, validates field ranges, and converts a live anchored hint into a `Tier 0` `InputField`. | PTY byte transport. |
| `TraceRecorder` | `predict/trace.rs` | Optional JSONL writer behind `HERDR_MOSH_PREDICT_TRACE=<dir>`; records inputs, acks, hints, and RLE-compressed 16-row frame windows around the cursor. | Production state decisions. |

### 3.4 Required Updates to `src/mosh/outage.rs`

Three small internal changes inside `src/mosh/outage.rs` (zero upstream lines):

1. **Cursor-only painting (fixes Left/Right bug):** Today `Facade::paint_at` returns early at `outage.rs:221` when `output.cells.is_empty()`. Left/Right arrow predictions move the hardware cursor without touching any cell; change the early exit to `if output.cells.is_empty() && output.cursor.is_none() { return; }`.
2. **Rich `PaintCell` styling:** Extend `PaintCell` with `bg: Option<u32>` and `reversed: Option<bool>` (default `None` = preserve underlying cell's `bg` / `modifier`). This lets:
   - `Backspace` and placeholder-blanking paint `" "` with the box's `fill_bg` (critical for `codex` `rgb(55,54,52)` and `opencode` `rgb(30,30,30)`),
   - `pi` software-cursor prediction un-reverse the previous cursor cell (`reversed: Some(false)`) and reverse the new predicted cursor cell (`reversed: Some(true)`),
   - `Up`/`Down` box-growth shifts preserve the exact `fg`/`bg`/`modifier` of shifted text and border rows (add `fg: Option<u32>` and `modifier: Option<u16>` or carry `CellStyle` on `PaintCell`).
3. **Recompose on `ClearPane` (`Paste`):** Fixes review finding 15: `Predictor::tap` returns `bool` meaning "needs recompose" (`true` both when a prediction was added *and* when previously visible predictions were cleared by `Paste`).

---

## 4. Core Prediction Logic Specification

### 4.1 Input Classification (`InputClass`)

```rust
enum InputClass {
    Printable(String),   // unmodified or Shift-only Press/Repeat, non-control text
    Backspace(u16),      // KeyCode::Backspace, empty modifiers, count 1..=16
    Left(u16),           // KeyCode::Left, empty modifiers, count 1..=16
    Right(u16),          // KeyCode::Right, empty modifiers, count 1..=16
    EpochBreak,          // Enter, Tab, Esc, Up, Down, Home, End, Delete, Ctrl/Alt/Super combos, repeat > 16
    ClearPane,           // Paste(_)
    Ignore,              // KeyKind::Release, KeyCode::Null, Mouse
}
```

- Every `ClientPaneInputEvent` still increments `pane.sent += 1` so server and client `input_seq` stay in lockstep.
- `Backspace`/`Left`/`Right` with any modifier (`Ctrl`, `Alt`, `Super`, `Shift`) classify as `EpochBreak`: word deletion (`Alt+Backspace`, `Ctrl+W`) and word navigation (`Ctrl+Left`/`Alt+Left`) have agent-specific tokenization rules.
- Held keys (`repeat_count` in `2..=16`) execute the single-step transition `repeat_count` times under the same `seq`, stopping early on boundary/epoch break.

### 4.2 Effective Cursor Resolution (`CursorSource`)

Given `surface: &PaneSurfaceFrame` and `surface_pane: &PaneSurfacePane`:

1. **Scrolled-back guard:** If `surface_pane.scroll.is_some_and(|s| s.offset_from_bottom > 0)`, return `None` (never predict into scrollback).
2. **Hardware visible cursor:** If `surface.frame.cursor` is `Some(c)` with `c.visible == true` and `(c.x, c.y)` inside `surface_pane.inner_rect`, return `EffectiveCursor { x: c.x, y: c.y, source: CursorSource::Hardware }`.
3. **OSC 7502 hint cursor (Step 6):** If an active, non-expired `Osc7502Hint` is anchored inside `surface_pane.inner_rect`, return `EffectiveCursor { x: hint.anchor_x, y: hint.anchor_y, source: CursorSource::Hint }`.
4. **Verified software reverse-video cursor (`pi`):** If `surface.frame.cursor` is `Some(c)` with `c.visible == false` and `(c.x, c.y)` inside `surface_pane.inner_rect`:
   - Check that cell `(c.x, c.y)` has `Modifier::REVERSED` set (`modifier & REVERSED != 0`).
   - Run the horizontal-rule / bg-card box scan around `c.y`.
   - Confirm `(c.x, c.y)` lies inside the detected box content area **and** the box content area contains **exactly one** grapheme with `Modifier::REVERSED` (1 cell, or 2 adjacent cells if wide grapheme — never a multi-cell menu highlight bar).
   - If all checks hold, return `EffectiveCursor { x: c.x, y: c.y, source: CursorSource::SoftwareReversed }`.
5. Otherwise return `None` (no prediction).

### 4.3 Profile-Free Input-Box Detection (`FieldDetector`)

`FieldDetector::detect` runs only for the focused/typed pane (never across background panes) when starting from a settled surface or when `Judge` processes a new `surface_revision`. It inspects at most 16 rows above and below the cursor (O(width × 32) cells, < 5 µs, zero allocations in the unframed path).

#### Tier 0 — Active OSC 7502 Hint (Step 6)
If a valid `Osc7502Hint` is anchored at `(ax, ay)`:
- `first_row_left = ax.saturating_sub(hint.col)` (for `hint.row == hint.lrow`, else `cont_left = ax.saturating_sub(hint.col)`).
- `wrap_right = cont_left + hint.width`.
- `content_top = ay.saturating_sub(hint.row)`, `content_bottom = content_top + hint.rows.saturating_sub(1)`.
- `wrap_mode = WrapMode::Word` (pi-tui's word wrap; exact `pre`/`post` available).
- `framing = FramingKind::Hint`.

#### Tier 1 — Horizontal-Rule Box (`claude`, `agy`, `pi`, `hermes`, and 4-sided boxes)
1. **Find top rule:** Scan upward from `cy - 1` down to `max(rect.y, cy - 16)` for the nearest row where ≥ 80% of `rect.width` (or ≥ 80% of a contiguous horizontal span containing `cx` of width ≥ 20) consists of horizontal box-drawing glyphs (`─`, `━`, `═`, optionally bounded by corner glyphs `╭╮┌┐╔╗`). Call its row `top_rule_y` and horizontal span `[span_l, span_r)`.
2. **Find bottom rule:** Scan downward from `cy + 1` up to `min(rect.bottom() - 1, cy + 16)` for a matching horizontal rule spanning the same `[span_l, span_r)`. Call its row `bot_rule_y`.
3. **Bounds sanity:** Require `bot_rule_y > top_rule_y + 1` and `bot_rule_y - top_rule_y - 1 <= MAX_BOX_ROWS` (16).
4. **Optional vertical side borders:** Check if every interior row `y in (top_rule_y + 1)..bot_rule_y` has vertical border glyphs (`│`, `┃`, `║`) at `span_l` and `span_r - 1`. If so, inset `[inner_l, inner_r)` past the vertical walls (and 1 col of symmetric padding if blank). Otherwise `[inner_l, inner_r) = [span_l, span_r)`.
5. **Prompt & left columns:** Inspect `box_top = top_rule_y + 1` at `inner_l`:
   - If cells at `(inner_l, box_top)` and `(inner_l + 1, box_top)` match `(PROMPT_GLYPH, ' ' | '\u{00A0}')` where `PROMPT_GLYPH ∈ {'❯', '>', '›', '»', '$', '%', 'λ'}`, set `first_row_left = inner_l + 2`; else `first_row_left = inner_l`.
   - Determine `cont_left`:
     - If `content_rows >= 2` (box is already multi-line), read `cont_left` directly from the first non-space cell of `box_top + 1` (clamped to `[inner_l, first_row_left]`).
     - Else if `calibration.cont_left` is `Some(c)` (and `c ∈ [inner_l, first_row_left]`), use `c`.
     - Else default `cont_left = first_row_left` (exact for `claude`, `agy`, `pi`; `hermes` self-calibrates to `inner_l` on wrap #1).
6. **Right wrap edge:** `wrap_right = calibration.wrap_right.unwrap_or(inner_r).min(inner_r)`.
7. **Wrap mode:** `calibration.wrap_mode.unwrap_or(WrapMode::Word)`.
8. **Growth direction:**
   - If `calibration.growth_dir` is `Some(dir)`, use `dir`.
   - Else inspect rows below `bot_rule_y` to find the last non-empty row `footer_end` (up to 4 rows below `bot_rule_y`). If `footer_end >= rect.bottom() - 1`, default `GrowthDir::Up` (bottom-pinned, e.g. `pi` or scrolled main-screen `claude`/`agy`/`hermes`); otherwise `GrowthDir::Down` (blank space below footer).
9. **Fill background:** `fill_bg = cell(cx, cy).bg` (or `0` if `SoftwareReversed` cursor, taken from the adjacent non-reversed cell on `cy`).

#### Tier 2 — Distinct-Background Band / Card (`codex`, `opencode`)
Runs if Tier 1 found no enclosing horizontal rules:
1. Compute `canvas_bg`: the modal (most frequent) `bg` color across 3 sample rows outside the cursor row (`rect.y`, `cy.saturating_sub(4)`, `rect.bottom() - 1` excluding `cy`).
2. Let `card_bg = cell(cx, cy).bg`. Require `card_bg != canvas_bg` (if `SoftwareReversed`, sample `(cx + 1, cy)` or `(cx - 1, cy)`).
3. Expand left/right from `cx` on `cy` while `cell.bg == card_bg` → `[card_l, card_r)`. Require `card_r - card_l >= 20`.
4. Check `card_l > rect.x` and `cell(card_l - 1, cy).symbol ∈ {"┃", "│", "▎", "▏", "▌"}`; if so, record `left_chrome = Some((card_l - 1, cell_style))`.
5. Expand vertically up/down from `cy` while the row has `cell.bg == card_bg` across `[card_l, card_r)`:
   - **Trim internal card chrome (handles `opencode`):**
     - Strip leading all-blank top-padding row(s) of the card (`r24` in `opencode`).
     - Stop downward expansion at an all-blank spacer row inside the card (`r28` in `opencode`, which separates user input from the card's model/status bar `r29..r30`).
6. **Prompt vs symmetric inner padding:**
   - Check `(card_l, box_top)` for `(PROMPT_GLYPH, ' ' | '\u{00A0}')`: if found (`codex`'s `› `), `first_row_left = card_l + 2`, `right_pad = 0`.
   - Else count leading spaces on `box_top` before the first non-space cell or cursor (up to 4 cols; `opencode` has 2): set `left_pad`, and apply symmetric `right_pad = left_pad` → `first_row_left = card_l + left_pad`, `cont_left = first_row_left`, `wrap_right = calibration.wrap_right.unwrap_or(card_r - right_pad)`.
7. **Growth direction:**
   - If `calibration.growth_dir` is `Some(dir)`, use `dir`.
   - Else if `card_l > rect.x + 2` and `bot_edge < rect.bottom() - 8` (floating centered card like `opencode`'s welcome screen), use `GrowthDir::Fixed` (do not shift card vertically until calibrated or bottom-pinned).
   - Else if footer below card reaches `rect.bottom() - 2`, use `GrowthDir::Up` (`codex`, in-session `opencode`); else `GrowthDir::Down`.

#### Tier 3 — Unframed Fallback (`bash`, `zsh`, unknown TUIs)
- `FramingKind::Unframed`: single row `cy..=cy`, `wrap_right = rect.x + rect.width`, `wrap_mode = WrapMode::None` (no speculative wrap; stops at `wrap_right`).
- Left boundary for Backspace/Left: `prompt_left` = column immediately after the last recognized prompt delimiter (`"$ "`, `"% "`, `"# "`, `"❯ "`, `"> "`, `"› "`) to the left of `cx` on row `cy`, if present; otherwise clamped to `epoch_origin_x` (the settled cursor column when the epoch began). Never erases or steps into a shell prompt.

#### Placeholder Detection
A single-row framed box (`box_top == box_bottom`) is marked `placeholder_active = true` when:
- Effective cursor is at `(first_row_left, box_top)`, AND
- Non-blank cells exist to the right of `first_row_left` on `box_top`, AND
- Every non-blank cell at `x >= first_row_left` on `box_top` is placeholder-styled: `Modifier::DIM`, `Modifier::ITALIC`, or muted/low-contrast grey `fg` (ANSI color `8`, ANSI 256-color `102`/`136`/`238..=248`, or RGB where `max(r,g,b) <= 150` and `max - min <= 20`).

When `placeholder_active == true`, logical `row_content_end = first_row_left`:
- The first typed printable character paints at `first_row_left` and cosmetically blanks `[first_row_left + w .. wrap_right)` with `fill_bg` (only the typed cell is checked by `Judge`, not the cosmetic blanking, or blanking is checked only after placeholder clears).
- Pressing `Right` or `Backspace` on an active placeholder is an `EpochBreak` (never walks into placeholder text).

#### Losing the Box
On every confirmed `surface_revision`, `FieldDetector::detect` re-evaluates:
- If a previously framed pane transitions to `Unframed`, or the framing kind changes (e.g. a modal dialog/permission prompt replaces the box, or the agent exits back to the shell), or the confirmed cursor lands outside `[box_top..=box_bottom]`:
  - Clear any pending predictions, break epoch (next epoch hidden), and drop `WrapCalibration` if `FramingKind` changed.

### 4.4 Virtual Buffer, Checkpoints & Keystroke Transitions

Instead of a flat `Vec<Prediction>` (which cannot represent Backspace erasing an earlier prediction or shifting mid-line cells), `PaneState` maintains:

- **`base_revision: u64`**: surface revision from which `EditBuffer` was initialized (must satisfy the settled precondition when `checkpoints.is_empty()`: `ack.seq >= before && surface.surface_revision >= ack.revision`, or `before == 0`).
- **`field: InputField`**: detected field geometry at `base_revision`.
- **`rows: Vec<VirtualRow>`**: mutable copy of the box's rows (plus up to 4 adjacent chrome/footer rows if `GrowthDir` shifts them on wrap). Each cell holds `(symbol, fg, bg, modifier, from_base: bool, base_symbol: String)`.
- **`cursor: (u16, u16)`**: current predicted cursor in surface coordinates.
- **`checkpoints: VecDeque<Checkpoint>`** (max capacity `64`; exceeding 64 stops creating new predictions until older ones settle):

```rust
struct Checkpoint {
    seq: u64,
    epoch: u64,
    created_at: Instant,
    op: PredictedOp,
    cursor_after: (u16, u16),
    /// Exact snapshot of cells modified or shifted by this checkpoint (used to validate
    /// this checkpoint if an ack lands on `seq` or a coalesced later `seq`).
    expected: Vec<ExpectedCell>,
    /// Row shift applied to pre-existing box rows by this op (-1 on Up wrap, 0 otherwise).
    box_row_delta: i16,
    /// True iff this op is a Printable insert whose cell strictly changed from the pre-epoch
    /// surface and is not a password mask glyph.
    can_earn_credit: bool,
}
```

#### Exact Transition Rules

Let `(cx, cy) = buffer.cursor`, `row_left = if cy == field.box_top { field.first_row_left } else { field.cont_left }`, and `row_end = last non-space cell column + width on row cy` (clamped `>= row_left`, and `== row_left` when `placeholder_active`).

1. **`Printable(text)`** (iterating over `text.graphemes(true)`):
   - Let `w = grapheme.width() as u16`. If `w == 0`, stop predicting (`cursor = None`).
   - **Case A — End of row (`cx >= row_end`) and fits (`cx + w <= field.wrap_right`):**
     - If `placeholder_active`: cosmetically blank `[row_left .. field.wrap_right)` with `fill_bg` and set `placeholder_active = false`.
     - Write `grapheme` at `(cx, cy)` (and empty continuation cell at `cx + 1` if `w == 2`), advance `cx += w`.
     - `can_earn_credit = (base_symbol_at(cx, cy) != Some(grapheme)) && !is_mask_glyph(grapheme)`.
   - **Case B — Mid-line insertion (`cx < row_end`) and fits (`row_end + w <= field.wrap_right`):**
     - Shift `rows[cy][cx .. row_end]` right by `w` cells.
     - Write `grapheme` at `(cx, cy)`, advance `cx += w`.
     - Record all cells in `[cx .. row_end + w)` in `expected`.
     - `can_earn_credit = !is_mask_glyph(grapheme)` and cell at original `cx` changed.
   - **Case C — End of last row (`cy == field.box_bottom && cx >= row_end`) and overflows (`cx + w > field.wrap_right`):**
     - Only allowed if `field.framing != FramingKind::Unframed` AND `field.wrap_mode != WrapMode::None` AND `field.growth_dir != GrowthDir::Fixed` AND current box height `< MAX_PREDICTED_BOX_ROWS` (6) AND room exists to grow in `growth_dir`. Otherwise stop predicting (`cursor = None`, do *not* break epoch so already-predicted text stays painted).
     - **If `WrapMode::Char`:**
       - Allocate `new_row` according to `growth_dir` (see below), write `grapheme` at `(field.cont_left, new_row)`, set `cursor = (field.cont_left + w, new_row)`.
     - **If `WrapMode::Word`:**
       - If `grapheme` is whitespace (`" "`): stop predicting at this boundary (`cursor = None`, let server decide trailing-space wrap).
       - Else scan left from `cx` on `cy` to find `word_start` (first cell after the last `' '` on `cy`, stopping at `row_left`).
       - Let `word_len = cx - word_start`.
       - Allocate `new_row` according to `growth_dir`:
         - If `word_start > row_left` and `word_len + w <= field.wrap_right - field.cont_left`: move `[word_start .. cx)` from previous row to `field.cont_left` on `new_row`, blank vacated `[word_start .. cx)` on previous row with `fill_bg`, append `grapheme` at `field.cont_left + word_len`, set `cursor = (field.cont_left + word_len + w, new_row)`.
         - Else (single unbroken token wider than line → hard break): write `grapheme` at `(field.cont_left, new_row)`, set `cursor = (field.cont_left + w, new_row)`.
     - **Allocating `new_row`:**
       - `GrowthDir::Down`: require `bottom_chrome_end + 1 < rect.bottom()`; shift bottom border & footer rows down by 1 in overlay; initialize `new_row = box_bottom + 1` with `fill_bg` and `left_chrome`; `box_bottom += 1`, `box_row_delta = 0`.
       - `GrowthDir::Up`: require `top_chrome_start > rect.y`; shift top border & existing content rows `[box_top ..= box_bottom]` up by 1 (`y -> y - 1`); initialize `new_row = box_bottom` with `fill_bg` and `left_chrome`; `box_top -= 1`, `box_row_delta = -1`.
   - **Case D — Mid-line insertion that overflows `wrap_right` (multi-line reflow):**
     - `EpochBreak` (let server reflow; safe and simple).

2. **`Backspace` (stays in the SAME epoch — does NOT break epoch!):**
   - If `placeholder_active`: `EpochBreak`.
   - Let `min_left = if field.framing == FramingKind::Unframed { field.first_row_left.max(epoch_min_left) } else { row_left }`.
   - **Case A — Inside current row (`cx > min_left`):**
     - Find width `dw` of the grapheme immediately left of `cx`: if `cell(cx - 1)` is a wide continuation (`symbol == ""`) and `cx >= min_left + 2`, `dw = 2`, else `dw = 1`.
     - Let `del_x = cx - dw`.
     - If `cx >= row_end` (end-of-line Backspace): overwrite `[del_x .. cx)` with `" "` + `fill_bg`; set `cx = del_x`.
     - If `cx < row_end` (mid-line Backspace): shift `[cx .. row_end)` left by `dw`, overwrite `[row_end - dw .. row_end)` with `" "` + `fill_bg`; set `cx = del_x`.
     - `can_earn_credit = false` (Backspace can **never** reveal a hidden epoch).
   - **Case B — At `cont_left` on a wrapped row (`cy > field.box_top && cx == field.cont_left`):**
     - If this wrapped row was allocated speculatively inside the current unacked buffer AND is now empty: undo the speculative wrap (restore previous row state and `box_top`/`box_bottom`).
     - Otherwise (crossing back into a server-confirmed prior row where word re-wrap may occur): `EpochBreak` (1 key waits 1 RTT; subsequent Backspaces on the upper row predict immediately).
   - **Case C — At `min_left` on row 0 (`cy == field.box_top && cx <= min_left`):**
     - `EpochBreak` (never predict erasing the prompt glyph or left border).

3. **`Left` (stays in the SAME epoch):**
   - If `placeholder_active` or `cx <= min_left`: `EpochBreak` (do not guess wrapping backward to the previous row or stepping into the prompt).
   - Step left by `dw` (`2` if `cell(cx - 1).symbol == ""` and `cx >= min_left + 2`, else `1`): `cx -= dw`.
   - `expected = []` (only `cursor_after` changes), `can_earn_credit = false`.

4. **`Right` (stays in the SAME epoch):**
   - If `placeholder_active` or `cx >= row_end`: `EpochBreak` (do not walk past end-of-line into padding or across rows).
   - Step right by `rw = max(1, cell(cx).symbol.width())`: `cx += rw`.
   - `expected = []`, `can_earn_credit = false`.

### 4.5 Epochs, Coalesced Judging, and the Stricter Reveal Rule

#### What Starts and Ends an Epoch
- **Same epoch:** `Printable`, modeled `Backspace`, modeled `Left`, modeled `Right`, `Ignore`.
- **New hidden epoch (`break_epoch`):** `Enter`, `Tab`, `Esc`, `Up`, `Down`, `Home`, `End`, `Delete`, `Ctrl`/`Alt`/`Super` keys, boundary `EpochBreak`, `Paste` (`ClearPane`), pane `inner_rect` resize, echo loss, `Wrong` judgment, no-ack `Timeout` (`0679020a`), box loss, or out-of-band server cursor jump.
- Initial epoch 0 on a fresh connection generation starts visible, matching existing Phase 4 behavior (an existing test `r8_wrong_prediction_cleared_within_rtt_plus_50ms_plus_render` verifies this); every subsequent epoch starts in `hidden_epochs`.

#### Judging Against a Confirmed Frame (`Judge::judge`)
Runs in `Predictor::paint` whenever `pane.checkpoints` is non-empty:

1. **Early out-of-band mismatch check (even before an ack arrives):**
   - If `surface.surface_revision > pane.last_observed_revision`:
     - Resolve `eff_cursor = FieldDetector::effective_cursor(surface, surface_pane)`.
     - If `eff_cursor` is `None` (cursor disappeared, e.g. modal/loading screen) OR `eff_cursor` is not equal to the baseline cursor AND not equal to any `c.cursor_after` in `pane.checkpoints`:
       - The application moved the cursor on its own (dialog, async rewrite, command output). Clear all checkpoints immediately, break epoch, and emit `Judgment::Wrong` (only counting toward `WithdrawalBreaker` if any checkpoint had been visibly painted).
     - Also check `tns`'s "cursor passed a guess without leaving it" rule: if `eff_cursor` equals `c.cursor_after` for some checkpoint `c`, verify `c`'s `expected` cells match `surface`; if not, clear immediately (`Judgment::Wrong`).

2. **Ack-covered settlement (`ack_seq`, `ack_revision`) when `surface.surface_revision >= ack_revision`:**
   - Because `server_hooks.rs` can coalesce multiple fast keystrokes (`K`, `K+1`, …) into one rendered `surface_revision` (`echoes_in_one_render_are_acked_cumulatively_after_the_grace`), the frame at `ack_revision` represents **some** prefix `1..=M` where `M >= ack_seq`.
   - Scan candidate checkpoints `idx` from the newest checkpoint down to the last checkpoint with `seq <= ack_seq` (i.e. all checkpoints at index `>= first_covered_tail`):
     - A candidate checkpoint `C_m` **matches** `surface` iff:
       1. `eff_cursor == Some((C_m.cursor_after.0, C_m.cursor_after.1))` (accounting for software cursor in `pi` and hardware cursor elsewhere), **AND**
       2. Every cell in the cumulative virtual-row diff through `C_m` (for rows touched by `..=m`, adjusted for any `box_row_delta` applied by `..=m`) matches `surface`'s cell `symbol`.
   - **If a matching `C_m` is found (largest `m` wins):**
     - **Reveal-credit check** (refining `7f7fde52` and `tns`):
       For every hidden epoch represented in `checkpoints[..=m]`, remove that epoch from `hidden_epochs` **if and only if** at least one checkpoint `c` in `checkpoints[..=m]` belonging to that epoch has:
       1. `c.can_earn_credit == true` (it was a `Printable` insert whose cell symbol strictly changed from the pre-epoch surface, and `symbol ∉ MASK_GLYPHS` where `MASK_GLYPHS = ["*", "•", "●", "·"]`), **AND**
       2. `eff_cursor` strictly moved from the pre-epoch baseline cursor AND equals `C_m.cursor_after` (the cursor sits directly behind the confirmed run), **AND**
       3. `c`'s predicted cell still holds its typed character in `surface` (was not subsequently erased to blank by a Backspace in the same coalesced batch — otherwise typing `'a'` + `Backspace` at a no-echo prompt cannot leak!).
     - Pop `checkpoints[..=m]`, rebase `EditBuffer` onto `surface` + remaining `checkpoints[m+1..]`, and record `Judgment::Confirmed`.
     - If `surface`'s detected box grew from `H` to `H + 1` rows compared to `base_field`, invoke `WrapCalibration::observe_growth(prev_surface, surface)`.
   - **If NO candidate `C_m` with `m >= ack_seq` matches:**
     - `Judgment::Wrong`: clear all checkpoints, reset `EditBuffer`, start a new hidden epoch (`break_epoch`).
     - If any cleared checkpoint belonged to a **visible** epoch (had been painted to the user), record a visible withdrawal timestamp in `WithdrawalBreaker`.
     - Still run `WrapCalibration::observe_growth(prev_surface, surface)` if the confirmed frame shows a new wrapped row (this is how `hermes` learns `(WrapMode::Char, cont_left = 0)` on its single first-wrap withdrawal!).

#### Visible Withdrawal Circuit Breaker (`WithdrawalBreaker`)
- Keeps a bounded ring of timestamps of **visible** `Wrong` judgments per pane (hidden-epoch probes at password prompts never count).
- If 4 visible withdrawals occur within 10 seconds on a pane, pause prediction on **that pane only** for 15 seconds (`suppressed_until = now + 15s`).
- Reset the cooldown early if the pane resizes, its `FramingKind` changes, or an OSC 7502 hint arrives.

#### Painting (`EditBuffer::paint_output`)
- If no checkpoint in `checkpoints` belongs to a visible epoch: emit empty `PaintOutput` (paint nothing, do not move cursor).
- Otherwise compute the minimal cell diff between `EditBuffer`'s current `rows` (only reflecting checkpoints in visible epochs) and `surface`:
  - Emit a `PaintCell` for each changed cell (preserving `fill_bg` on erased/blanked cells, setting `underline = srtt > 160ms` on newly predicted text cells).
  - Cursor presentation:
    - If `cursor_source == CursorSource::Hardware | Hint`: set `output.cursor = Some(predicted_cursor)` (clamped to `inner_rect`).
    - If `cursor_source == CursorSource::SoftwareReversed` (`pi`): emit `PaintCell { reversed: Some(false) }` on the confirmed frame's reversed cell (if different) and `PaintCell { reversed: Some(true) }` on `predicted_cursor`; leave `output.cursor = None` (hardware cursor stays hidden).

---

## 5. Safety Properties & Invariants

| Safety Property | Invariant | Mechanism & Verification |
|---|---|---|
| **No password / no-echo leakage** | Wrong reveals at a no-echo or masked prompt = **0**. | `Enter`, `Paste`, resize, timeout, `Wrong`, and box loss start a hidden epoch. Hidden epochs paint 0 cells and 0 cursor moves. `Backspace`/`Left`/`Right` have `can_earn_credit = false`. Typing `' '` at a blank no-echo cell fails the cursor-moved check (`cursor_after != cursor`). Typing `'*'`, `'•'`, `'●'`, `'·'` at a masked prompt settles silently with `can_earn_credit = false`. Typing `'a'` + `Backspace` coalesced settles silently because `'a'` does not hold on screen. |
| **No lingering wrong guess** | Every wrong guess disappears on the deciding frame (≤ 1 RTT + 50–100 ms + 1 render), or immediately on out-of-band cursor movement. | Ack-gated `Judge` clears all pane checkpoints on mismatch; early cursor-jump check catches async modals before the ack; `0679020a` timeout stalls & clears uncovered predictions; `WithdrawalBreaker` pauses chronic misbehaving TUIs for 15 s after 4 visible withdrawals in 10 s. |
| **Unrecognized layout fallback** | Unknown TUIs and plain shells never suffer corrupted wrap overlays. | `FieldDetector` defaults to `FramingKind::Unframed` (`WrapMode::None`, stops at right edge, clamps Backspace/Left to prompt or `epoch_origin_x`). Hidden hardware cursors are ignored unless verified as a unique 1-grapheme `Modifier::REVERSED` cell inside a framed box (or backed by OSC 7502). |
| **Multiplicative perf bound** | Zero per-background-pane work. | `FieldDetector` and `EditBuffer` run solely for the typed/active pane on `tap` and on `paint` when `checkpoints` is non-empty; scan window is bounded to ±16 rows around cursor; `blocks_fast_path` remains false when no predictions exist. |
| **Wire & fork contract** | Frozen generation-1 bincode structs and `PROTOCOL_VERSION` stay byte-identical. | All fork metadata rides on `EndpointControl` JSON (`x-mosh.echo-ack.v1`, `x-mosh.editor-hint.v1`), silently ignored by older peers. Steps 1–5 add 0 upstream lines; Step 6 adds 1. |

---

## 6. Optional Application Hints: OSC 7502 (`pi-editor-hints`)

### 6.1 Wire Format (v1, from `github.com/sacheendra/pi-editor-hints`)

Cooperating agents emit an OSC 7502 sequence immediately before positioning the cursor on every render where the input editor has focus (and omit it when a dialog or selector replaces the editor):

```text
ESC ] 7502 ; k=v:k=v:... ST    (ST = ESC \ or BEL)
```

Example:
`ESC]7502;v=1:seq=4:keys=4:row=0:rows=1:col=4:width=79:lrow=0:ac=0:pre=aGnwn5iA:post=ESC\`

| Field | Type | Meaning |
|---|---|---|
| `v` | `u8` | Protocol version (`1`; unknown versions ignored). |
| `seq` | `u64` | Increments when hint content changes; repeats on unchanged redraws still update anchor position. |
| `keys` | `u64` | Cumulative input events received by the editor (`handleInput`); compare deltas from the hint where prediction started. |
| `row` | `u16` | Cursor visual row inside content area (0-based; top border is -1). |
| `rows` | `u16` | Visible content rows between borders. |
| `col` | `u16` | Cursor visual column inside content area (0-based, after `paddingX`). |
| `width` | `u16` | Exact wrap width in columns used by the editor's word wrap. |
| `lrow` | `i32` | Visual row where current logical line starts (negative if scrolled off). |
| `ac` | `0 \| 1` | `1` when autocomplete menu is open, else `0`. |
| `pre` / `post` | base64 UTF-8 | Current logical line before / after cursor (omitted if `trunc=1`, > 2048 B). |
| `trunc` | `0 \| 1` | Optional; `1` if `pre`/`post` omitted. |

Unknown additive fields (`pi`, `ext`, `kb`, `st` used by `replica.mjs`) are ignored safely by `HintDecoder`.

### 6.2 Carrying OSC 7502 from Server PTY to Frame-Based Client

Because Herdr's client receives rendered `PaneSurfaceFrame` cell grids rather than the raw PTY byte stream, OSC 7502 must be intercepted on the server (where PTY bytes are fed into `libghostty-vt`) and forwarded to subscribed mosh clients alongside `surface_revision`.

**Recommended for the fork — Option 6A (1 upstream hook line, zero `libghostty-vt` patches):**
1. **Server byte scanner (`src/mosh/server_hooks.rs`):** Add a single tagged hook line in `src/pane/terminal.rs:1406` (directly beside `core.decscusr_tracker.observe(bytes)`) that runs a lightweight streaming scanner over PTY chunks before/around `libghostty-vt` processing:
   - Fast path (99.99% of bytes): `memchr` scan for `0x1b` followed by `]7502;`. Zero overhead when no OSC 7502 is present.
   - When an OSC 7502 sequence completes inside a chunk: feed the bytes *before* the OSC to `libghostty-vt`, read the terminal's current cursor `(anchor_x, anchor_y)` (exact cell anchoring per `pi-editor-hints` spec!), feed the remaining bytes, and store `AnchoredHint { raw, anchor_x, anchor_y, content_revision }`.
   - **Scroll & erase invalidation:** Track newlines/scrolls after the anchor within the same frame to adjust `anchor_y`, and clear the stored hint if the anchored row is erased (`EL`/`ED`) or if a complete synchronized frame (`?2026h ... ?2026l`) finishes without emitting a fresh OSC 7502 (signals dialog/selector focus loss).
2. **Transport (`EndpointControl`, control lane):** Emit `x-mosh.editor-hint.v1` from `server_hooks::echo_due` whenever a subscribed pane's anchored hint changes (or clears to `null`):
   ```json
   {
     "pane_id": "w1:p1",
     "surface_revision": 42,
     "anchor_x": 12,
     "anchor_y": 48,
     "hint": "v=1:seq=4:keys=4:row=0:rows=1:col=4:width=79:lrow=0:ac=0:pre=...:post="
   }
   ```
   Advertise capability `"x-mosh-editor-hint-v1"` (or reuse `"x-mosh-echo-v1"` subscription since unknown `EndpointControl` kinds are safely ignored by older clients).
3. **Client consumption (`HintDecoder` in `predict/hint.rs`):**
   - Route `x-mosh.editor-hint.v1` in `outage.rs::Facade::observe_at` to `Predictor::on_editor_hint`.
   - Hold pending hints until `surface.surface_revision >= hint.surface_revision` (same ordering invariant as `EchoAck`).
   - When active, `FieldDetector` uses **Tier 0** geometry (`width`, `row`, `rows`, `col`, `lrow`, `anchor_x`, `anchor_y`) directly — exact wrap width even with custom `editorPaddingX`, exact `rows` cap, and exact cursor even with `?25l`!
   - When `pre`/`post` are present (`trunc != 1`), `EditBuffer` also knows exact logical text around the cursor (enabling exact Backspace across wrapped lines within the current logical line, exact paste-marker guard when `pre` ends with `[paste #N ...]`, and exact word-wrap matching `pi-tui`'s `wordWrapLine`).
   - When `ac == 1`, `Tab`/`Up`/`Down`/`Enter` continue to break epoch (menu navigation is never guessed); printable/Backspace/Left/Right still work in the input line.
   - Note: we explicitly do **not** spawn `node replica.mjs` on the client — pure Rust prediction from the hint's geometry + `pre`/`post` achieves nearly all the benefit at < 1 µs with zero Node dependency.

**Future upstreaming path — Option 6B (not for the fork):**
Implement an OSC 7502 parser inside vendored `libghostty-vt` mirroring upstream's `origin/osc7501` (`0008-backport-program-status-protocol.patch`) and expose `editor_hint()` on `TerminalState`. Deferred because modifying `libghostty-vt` exceeds the fork's diff budget and adds Zig rebuild friction.

---

## 7. Test Plan & Acceptance Criteria

### 7.1 Unit Tests (Pure State Machine, `src/mosh/predict/*.rs`)

All unit tests run purely in-process with synthetic `PaneSurfaceFrame`s (zero PTYs, zero wall-clock sleeps):

1. **Input classification:** `Backspace`, `Left`, `Right` (single & repeat `2..=16`), `Alt+Backspace`/`Ctrl+Left`/`repeat > 16` → `EpochBreak`, `Release`/`Null`/`Mouse` → `Ignore`.
2. **EditBuffer & Checkpoint transitions:**
   - Type `"abc"` → `Backspace` → `"d"` all in flight; partial ack at `seq 3` (`"abc"`) retires `1..=3` without `Wrong`; final ack at `seq 5` (`"abd"`) confirms cleanly.
   - Coalesced ack (`input_seq: 1`, `surface_revision: R`) when `R` already contains `seq 1 ('a') + seq 2 (Backspace)`: settles cleanly with zero `Wrong`.
   - Backspace over already-confirmed text on the same row; clamp at `first_row_left` (never erases `❯ ` or `$ `).
   - `Left` × 3, mid-line insert `'Z'`, `Right` × 2, mid-line `Backspace`: exact cell shifts and cursor-only `PaintOutput`.
   - Wide CJK/emoji graphemes (width 2): Backspace and Left/Right step by 2 columns, never splitting a wide cell.
3. **Stricter reveal rule (building on `7f7fde52`):**
   - Space typed at blank no-echo prompt: cursor stays at `(0, 1)` ≠ `(1, 1)` → `Wrong`, 0 painted.
   - `'*'`, `'•'`, `'●'`, `'·'` typed at masked prompt: settles silently, no reveal credit; next char fails → 0 painted.
   - `'a'` + `Backspace` coalesced at no-echo prompt: settles silently, no reveal credit → 0 painted.
   - `Backspace`/`Left`/`Right` alone in a hidden epoch: never reveal.
   - Coalesced `"ab"` at echoing prompt with cursor at `(col + 2, row)`: reveals epoch immediately.
   - Out-of-band cursor jump (modal dialog opens mid-epoch): clears before ack arrives.
4. **FieldDetector & Software Cursor:**
   - Golden synthetic frames constructed directly from our 6 observed agents (`claude` with NBSP `❯\u{00A0}`, `codex` bg-band, `agy` `> `, `pi` hidden cursor + 1-cell `REVERSED`, `opencode` centered `┃` + bg-card + internal model bar, `hermes` `❯ ` char-wrap) plus `bash`.
   - Adversarial non-boxes: password prompt (`Password: `), `less` status bar, `pi` trust dialog with multi-cell `REVERSED` selection row (rejected!), scrolled-back pane (rejected!).
   - Placeholder detection & cosmetic blanking on key 1; `Right` on placeholder breaks epoch.
5. **Soft wrap & 1-wrap `WrapCalibration`:**
   - Word wrap with `GrowthDir::Down` (Claude/agy) and `GrowthDir::Up` (Codex/pi); verifies shifted row coordinates survive partial acks.
   - Hermes first-wrap calibration: default `Word` guess withdraws once on wrap #1, `WrapCalibration` learns `(Char, cont_left = 0)` from the confirmed 1→2 frame, wrap #2 predicts with 0 withdrawals.
   - Opencode welcome screen (`GrowthDir::Fixed`): no speculative vertical shift; intra-row edits still predicted.
   - Box loss (modal replaces bottom border): drops `InputField`, clears predictions, hides next epoch.
   - `WithdrawalBreaker`: 4 visible withdrawals in 10 s pauses pane for 15 s; 4 hidden password probes do *not* trip or leak.
6. **OSC 7502 `HintDecoder` (Step 6):**
   - Valid v1 hints (including base64 UTF-8 `pre`/`post`, `ac=1`, `trunc=1`, extra replica fields), malformed/unknown-version rejection, paste-marker detection (`[paste #1 +12 lines]`), sync-frame-without-hint drop.

### 7.2 Opt-In Trace Recorder & Deterministic Replay Harness (`tests/mosh_predict_replay.rs`)

- **Recording:** Enabled only when `HERDR_MOSH_PREDICT_TRACE=<dir>` is set (default off). Writes `<dir>/trace-<pid>.jsonl` with four event kinds: `frame` (RLE-compressed window of ±8 rows around the cursor with `(symbol, fg, bg, modifier)`, plus `cursor`, `inner_rect`, `alternate_screen_active`, `scroll_offset`, `surface_revision`), `input` (`seq`, `ClientPaneInputEvent`), `ack` (`input_seq`, `surface_revision`), and `hint` (optional OSC 7502). Documented with the same privacy warning as shell history.
- **Offline Replay:** `tests/mosh_predict_replay.rs` replays recorded (or sanitized synthetic) traces through `Predictor` at simulated RTTs of **100 ms**, **300 ms**, and **500 ms** (with 50 ms server echo delay), computing:
  - `predicted_share`: fraction of modeled keystrokes (`Printable`, `Backspace`, `Left`, `Right`) visibly painted before server echo arrives.
  - `wrong_reveals`: count of visible wrong predictions withdrawn.
  - `password_reveals`: count of any painted cell or cursor move during a no-echo / masked prompt segment.
  - `median_paint_us` / `p95_paint_us`: pure state-machine latency per key.

#### Acceptance Numbers

| Scenario (300 ms simulated RTT) | Metric | Acceptance Bar |
|---|---|---|
| Steady-state multi-line agent typing (all 6 agent box styles, with typos, Backspace, Left/Right, 2–3 wrapped lines) | `predicted_share` | **≥ 85%** (vs ~45% baseline) |
| Steady-state agent typing (Claude, Codex, agy, pi, opencode) | `wrong_reveals` | **0** |
| Steady-state Hermes typing (uncalibrated session start) | `wrong_reveals` | **≤ 1** (wrap #1 calibration only; 0 thereafter) |
| Password prompt (`stty -echo`, space-first secret, `*`-masked secret, `'a'`+Backspace probe) | `password_reveals` | **0** (hard fail on > 0) |
| Full-screen non-echoing TUI (`less`, selection menu with reversed row) | `wrong_reveals` | **0** |
| Per-key `Predictor::tap` + `paint` CPU cost | median / p95 | **< 0.5 ms / < 2 ms** (keeps end-to-end key-to-paint < 5 ms) |

### 7.3 End-to-End Harness Tests (`tests/mosh_predict.rs`)

Extend the existing 150 ms one-way (`RTT = 300 ms`) fake-SSH + keeper + real Herdr server tests with:
- Backspace + retype in a shell stays in one visible epoch (0 wrong judgments, text appears before RTT).
- Left/Right + mid-line insert updates cursor and text before RTT.
- Space-first password into `stty -echo; cat` paints 0 cells (`paints == paints_before`).
- Tiny Python mock framed composer inside the remote pane (emulating horizontal-rule word-wrap and bg-band upward-growth boxes) confirms local soft-wrap appears before 1 RTT with 0 wrong judgments.

---

## 8. Ordered Implementation Plan

Each step is a small, independently testable and mergeable commit on `feat/mosh-predict-v2` (branched from `fix/mosh-review-findings`):

1. **Step 1 — Submodule split, `EditBuffer`/`Checkpoint` foundation & `outage.rs` paint fixes**
   - Split `predict.rs` into `predict/{mod,field,model,judge}.rs` (mounted via `#[path]`).
   - Replace flat `Vec<Prediction>` with `EditBuffer` + `VecDeque<Checkpoint>` (keeping exact existing behavior).
   - Fix `outage.rs` cursor-only paint early-return and `Paste` recompose (`tap` returns `true` on visible clear).
   - Verify all existing unit tests + `tests/mosh_predict.rs` + `scripts/mosh-diff-budget.sh` pass (0 new hook lines).

2. **Step 2 — Backspace, Left/Right arrows & single-row mid-line edits**
   - Extend `InputClass` with `Backspace`, `Left`, `Right` (bounded repeat `1..=16`).
   - Implement end-of-line & mid-line Backspace/insert and Left/Right transitions in `EditBuffer` without breaking epoch.
   - Implement coalesced-prefix checkpoint matching (`m >= ack_seq`) in `Judge`.
   - Implement `Unframed` prompt-boundary clamping (`epoch_origin_x` / shell prompt delimiters).
   - Add unit tests + e2e tests in `tests/mosh_predict.rs`.

3. **Step 3 — Stricter reveal rule refinements & withdrawal circuit breaker**
   - Refine `7f7fde52`'s `earns_credit`: require `can_earn_credit` (Printable only), extended `MASK_GLYPHS` (`*`, `•`, `●`, `·`), cursor directly behind confirmed run (`eff_cursor == C_m.cursor_after`), and cell still holding on screen (blocks `'a'` + Backspace coalesced leak).
   - Add early out-of-band cursor-jump clear in `Judge`.
   - Add `WithdrawalBreaker` (4 visible withdrawals in 10 s → 15 s pane cooldown).
   - Add adversarial password/mask/coalesced/modal unit tests + space-first e2e test.

4. **Step 4 — Profile-free `FieldDetector`, `pi` software cursor, placeholder handling & soft wrap**
   - Implement Tier 1 (horizontal-rule boxes, NBSP prompt support), Tier 2 (bg-band / `opencode` card with internal spacer trimming and symmetric padding), `CursorSource::SoftwareReversed` (`pi`), and placeholder detection/cosmetic blanking.
   - Implement `Word` and `Char` soft wrap with `GrowthDir::Down` and `GrowthDir::Up` overlay shifting + speculative wrap undo on Backspace.
   - Implement `WrapCalibration` observing confirmed `H → H+1` transitions.
   - Add golden frame tests for all 6 agents + adversarial non-box tests + mock-composer e2e test.

5. **Step 5 — Trace recorder & offline replay test suite**
   - Implement opt-in `HERDR_MOSH_PREDICT_TRACE=<dir>` JSONL recorder (`predict/trace.rs`).
   - Build `tests/mosh_predict_replay.rs` with 100/300/500 ms RTT simulation and committed sanitized traces covering all 6 agent box shapes, typos, wraps, password prompts, and menus; enforce the §7.2 acceptance bars.

6. **Step 6 — Optional OSC 7502 application hints (`pi-editor-hints`)**
   - Implement pure `HintDecoder` (`predict/hint.rs`) and Tier 0 geometry + `pre`/`post` logical-line integration in `FieldDetector` / `EditBuffer`.
   - Add the 1-hook-line PTY OSC 7502 scanner in `src/pane/terminal.rs:1406` and `x-mosh.editor-hint.v1` emission in `src/mosh/server_hooks.rs` + routing in `src/mosh/outage.rs`.
   - Verify `scripts/mosh-diff-budget.sh` passes (28/30) and add hint unit + e2e tests.

---

## 9. Open Decisions for the User (Non-Blocking Defaults Chosen)

1. **First-wrap speculation vs zero-mispredict calibration:** This design defaults framed boxes to `Word` wrap before wrap #1 (instant on 5 of 6 agents: `claude`, `codex`, `agy`, `pi`, `opencode`) and lets `hermes` self-calibrate on wrap #1 (at most 1 withdrawal per session). Alternative: hold wrap #1 across all agents until 1 RTT calibrates it (0 withdrawals on Hermes, 1 RTT lag on the very first wrap of every session).
2. **OSC 7502 hook-line trade-off:** Step 6 uses Option 6A (+1 upstream hook line in `src/pane/terminal.rs`, zero `libghostty-vt` patches) to stay within the 30-line fork diff budget (28/30). If the user prefers keeping Steps 1–5 at 27/30 and deferring OSC 7502 until upstream adopts it in `libghostty-vt` (Option 6B), Step 6 is cleanly separable and can be held without affecting Steps 1–5.

---

## 10. Post-Implementation Notes (Steps 1–6)

What changed from the design above while building it, and why. Branch `feat/mosh-predict-v2`.

### 10.1 Exact-fill probe (2026-12-05, pane_w = 157)

Each agent's prompt was filled to its wrap edge with a text ending in `" xy"`, then one and two more keys were typed:

| Agent | Wrap edge | Cursor on an exact fill | Next key |
|---|---|---|---|
| Claude Code 2.1.337 | pane_w − 2 (155) | Edge: stays on the row at 155 | Word wrap: `xyz` moves to row 2 |
| agy 1.5.25 | pane_w − 1 (156) | Edge | Word wrap |
| pi 1.7.0 | pane_w − 1 (156) | Edge: reversed space at 156 | Word wrap, box grows up |
| opencode 1.18.1 | card_right − 2 (114) | Edge: inside the 2-column pad | Word wrap, box grows up |
| Codex CLI 0.172.0 | pane_w − 1 (156) | **NextRow**: the box grows up at once, cursor on the new empty row | The next letter **pulls** `xyz` down |
| Hermes v0.23.3 | pane_w (157) | Edge: terminal pending wrap at 156 | Char wrap: the key lands at col 0 |

Wrap edges differ by agent (pane_w, pane_w − 1, pane_w − 2), so no default can be right for all of them. §9 decision 1 is therefore settled the other way: **wrap #1 is observed, never predicted.**

### 10.2 Calibration-first wrapping (replaces §4.3 default `Word` speculation)

- `WrapCalibration` keeps bounds rather than one value. `fits` is the largest text end seen on a row, and `overflows` is the smallest text end known to wrap. The wrap edge is exact once `fits + 1 >= overflows`.
- Until it is exact, text is predicted only up to the detected edge − 2 (`WRAP_MARGIN`), and no wrap is predicted.
- Learning sources:
  - Every settled frame a buffer is built on (passive), and every judged frame.
  - A word wrap gives `overflows = prev_row_end + 1 + first_word_len`.
  - A char wrap or a NextRow empty row gives the edge exactly.
- Char wrap is learned only from a row flush with the detected edge, when no blank was typed since the buffer's base frame. A word that fits exactly, then a space and the next word, looks the same on screen.
- `FillCursor { Unknown, Edge, NextRow }` is calibrated too. While it is `Unknown` and the edge is exact, prediction stops at the fill.
- A buffer rebuilt on a NextRow empty row follows the last acked key: a letter means pull the word down, a space means no pull, anything else stops. The wrap consumes the space invisibly, so the frame alone cannot tell.
- New verdict `Reflowed`: a buffer stopped at the wrap edge whose cells the next keys moved (word wrap) is dropped silently. That is not a withdrawal, and the epoch is unchanged. Only framed boxes ever stop at the edge.
- A footer below a box that grows down moves with it but is painted only, never judged (hint text changes once typing starts).
- A framed buffer is never built from a cursor on the last column of a full-width row with a non-blank cell under it. A pending wrap and a cursor on the last character look the same.

### 10.3 Judging and re-arming (§4.4–4.5)

- **One epoch per buffer.** `break_epoch` stops the buffer.
- **Reveal credit** also requires the credit cell to still show the typed grapheme.
- **Placeholder RGB:** greys need min ≥ 40, so near-black text on light themes is not taken for a placeholder.
- **Out-of-band check:** it fires only when the cursor vanishes or leaves the field's rows (the base and predicted box rows). Same-row disagreement is left to the ack, because unacked frames can be transiently inconsistent.
- **`Confirmed { through }`** advances the ack when a frame matches later keys than its ack, so the next key may start from that frame.
- **Cells-only judging:** a stopped buffer's full prefix is judged on cells alone only when the ack covers every checkpoint. An arrow changes no cell.
- **Re-arming during continuous typing:** the ack trails by about RTT / key gap events, so "every sent key acked" never holds mid-typing. When the client holds exactly the acked frame (equal revision), the keys in flight are replayed onto it as checkpoints. This happens only when every one of them is modelable; Enter, an epoch break or a clear blocks it.
- **Inside a framed box, an unmodeled edit stops prediction instead of breaking the epoch.** Unmodeled edits include a reflowing mid-line insert and an arrow crossing rows. A box that appears, vanishes or changes framing resets calibration and the breaker and breaks the epoch. Unframed lines keep the original Break rules.
- **Autosuggestions:** a suggestion is the first non-blank cell within 4 cells after the cursor that has placeholder style and was not typed. Backspace there breaks the epoch, and Right at the row end breaks it.

### 10.4 Trace and replay (§7.2)

- **Recorder:** `HERDR_MOSH_PREDICT_TRACE=<dir>` writes `trace-<pid>.jsonl`. Events are `link`, `ack`, `frame`, `input` and `paint`. A frame records ±16 rows around the cursor (the detector's scan range), run-length encoded. The recorder is driven from the outage facade, and the e2e harness forwards the variable to its client.
- **Replay location:** herdr has no library target, so `tests/` cannot link `Predictor`. The replay suite therefore lives in `src/mosh/predict/replay_tests.rs`, which the `predict` test filter matches.
- **What the suite simulates:**
  - The six agent boxes, using the geometry from §10.1 scaled to 80 columns.
  - A shell, no-echo and masked password prompts (space-first and `a` + Backspace probes included), a pager and a selection menu.
  - A 100/300/500 ms link with a 50 ms echo delay and a 110 ms key gap.
- **Scoring:** a key counts as predicted when the composed view (symbols, reverse video, cursor) equals what the application shows once it applies that key.
- **Recorded traces:** `HERDR_MOSH_PREDICT_REPLAY=<file> cargo test replay_a_recorded_trace -- --ignored --nocapture` replays a recorded trace.

Results at the time of writing (debug build):

| RTT | claude | codex | agy | pi | opencode | hermes |
|---|---|---|---|---|---|---|
| 100 ms | 96.4% | 95.4% | 95.4% | 95.4% | 92.8% | 93.8% |
| 300 ms | 92.2% | 90.6% | 90.6% | 90.2% | 86.3% | 88.9% |
| 500 ms | 88.9% | 86.6% | 86.6% | 86.6% | 82.1% | 85.0% |

- Wrong reveals are 0 for every agent at every RTT, Hermes included (the bar allowed 1).
- Password reveals are 0.
- `tap` + `paint` per key: median 17 µs, p95 42 µs.

### 10.5 Not done / follow-ups

- No mock-composer e2e in `tests/mosh_predict.rs`; the replay simulator covers the same paths without a PTY.
- No committed recorded traces yet. Sanitized recordings of the real agents can be added as replay fixtures once captured with the recorder.
- Left from a continuation row's first column to the row above is not modeled. Trailing spaces at a word-wrap break are invisible, so the cursor's target is unknown; prediction stops and resumes from the next acked frame.

### 10.6 Step 6: OSC 7502 application hints (Option 6A)

Kept in its own commit so it can be dropped at merge time with its one upstream line.

- **Server.** `src/mosh/editor_hint.rs` scans each pane's PTY output (hook: one tagged line in `pane/terminal.rs` beside the DECSCUSR tracker, the 28th budget line) and keeps the pane's latest `7502;` payload. A hint is cleared when a synchronized-output frame (`?2026h`…`?2026l`) ends without one (a dialog replaced the editor) or on an alternate-screen switch. The existing `echo_due` hook line now also passes `&self.app`, which resolves raw pane ids to public ones (0 net lines). Each changed hint goes to subscribed clients whose committed surface shows the pane as `x-mosh.editor-hint.v1` JSON `{pane_id, surface_revision, hint}`; `hint: null` means none.
- **Client.** `predict/hint.rs` parses `v`, `row`, `rows`, `col` and `width` and ignores every other field, `pre`/`post` included. An unknown version or a missing geometry field yields no hint. `field::apply_hint` is Tier 0, applied after `detect`. The hint's content-area origin (cursor minus `col`/`row`) must fall inside a detected framed box, starting on its top row with exactly `rows` rows and fitting in its columns. Otherwise the hint is stale and ignored. A fitting hint sets `wrap_right = left + width` with `wrap_exact`, so no margin applies and no first wrap has to be observed. Hints apply only once the surface revision is at or above the one they were sent with.
- **Hot path.** `observe_pty` runs on every PTY read. While no client is echo-subscribed it returns after one relaxed atomic load: no lock, no allocation. The last unsubscribe drops every scanner, and an application re-emits its hint on its next render. Each `echo_due` pass prunes panes that no longer resolve from both the scanner table and the per-client sent table.
- **`ac`.** No special handling: Tab, Up, Down and Enter already break the epoch in every state.
- **Staleness.** The sent `surface_revision` is the client's committed revision at send time, which may predate the render of the bytes that carried the hint. The geometry fit check, not the revision, is what rejects a hint that no longer matches the frame.
- **Tests.** Scanner unit tests (ST/BEL, split chunks, sync-frame clear, alt-screen clear, oversized OSC), the forwarding test, parser tests, and pi goldens (a hint predicts to the exact width; stale, wrong-shape, too-wide and v2 hints change nothing). e2e `editor_hints_travel_from_the_pane_to_the_predictor` checks that a `printf`'d OSC 7502 reaches the client predictor and that an alt-screen round trip clears it. Traces record `hint` events and replay feeds them back.

### 10.7 Current behaviour (as of 2026-12-07; replaces the former §§10.7–10.21)

This section is the specification of what the predictor does today. Where it differs from §§4–5, it wins. §10.8 lists what it replaced.

**Where prediction happens.** A *field* is found from the frame around the effective cursor (`predict/field.rs`): a box framed by rules or by a background band (`RuleBox`, `BgCard`), tried first, or an unframed shell line starting at the end of its prompt. The effective cursor is the hardware cursor, or inside a box a one-cell software cursor (reverse video, or a cell whose colours differ from the box's own). No colour is known to the predictor: hints and suggestions are told by the dim or italic attribute, or by having been seen to give way to a typed key (`Look`, learned through a probe: the first key typed before text in an unknown style is not predicted, and its echo tells). Predicted cells copy the style the field draws typed text in.

**Epochs.** Every epoch after the first starts hidden: its predictions are made and judged but not painted. It is revealed by a typed character that echoes literally where it was typed (not concealed, not a mask glyph), or by a confirmed Left, Right, Home, End, Up or Down over readable text. Keys whose effect was learned per pane (word jumps, clearing keys) never reveal one. An epoch that begins at an empty line or box whose prompt and hint were seen to echo before (in a revealed epoch, or in a session's first epoch, which is shown from its start) starts visible; a one-row box seen echoing with text in it is remembered as it will look empty and without a hint as well (its framing, its prompt and the text under it), which is how it stands after a submit when the session's first box showed a hint, and that epoch too starts visible (at most 8 remembered signatures of at least 8 cells; forgotten when a prediction there is wrong). Enter, a paste, a framing change and any key the model does not know break the epoch.

**Keys.**

| Key | Predicted as | Where |
|---|---|---|
| printable text | insert at the cursor, wrapping in a calibrated box | everywhere |
| Backspace | erase left; at the text's start a no-op; emptying the line leaves the hint unjudged; on the last row of a box whose wrap is known, the row's one word goes back behind the row above once it fits there and the box loses the row (`EditBuffer::rejoin`, `join_rows`, `shrink`) | not from a row above the last |
| Left, Right, Ctrl-B/F | cursor only; at the text's edges a no-op; in a box known to hold one text, off a row's start onto the end of the row above and off its end onto the start of the next | everywhere |
| Home, End, Ctrl-A, Ctrl-E | to the start or end of a one-row line; of a shell line that fills several rows, to the start of its first row and the end of its last (`InputField::line`: rows filled to the last column, or to the one before it where the line is seen to go on below, since the last cell may be a typed blank; the cursor is shown there and nothing more is predicted until the frame is). In a box of several rows each of the four keys goes to the end of the cursor's row or of its line (the rows that run on into one another, `InputField::line_rows`; rows a typed break made are lines of their own, told apart by whether the next row's first word would have fit, `runs_on`), as that key was seen to in this pane (`Effect::Line`, one per key: Claude Code takes Home to the row and Ctrl-A to the line). Where the row is the whole line nothing needs to be known. A key pressed where it would land is not predicted (Codex goes on to the next line) | learned per key on rows that run on |
| Up, Down | one row, clamped, keeping the column the run started from | boxes seen to hold one text |
| Up on the first row, Down on the last | what the box was seen to do there (nothing, or to the row's start or end); otherwise the key leaves the text | learned (`Profile`) |
| Ctrl-J, Shift-Enter, Alt-Enter | a new row where a break was seen to put the cursor; the first one in a pane is tried as a row under the text starting where the text does, unpainted until a frame agrees, when nothing but the cursor is shown | boxes; Enter in a shell |
| Alt-B/F, Alt- or Meta-arrows, Ctrl-arrows (held or repeated too) | a word jump within the row | learned word rule |
| Ctrl-C, Esc Esc (or the Alt+Esc a terminal makes of them) | the box emptied, as Backspace to nothing | learned, one-row framed box holding text |
| Delete, Ctrl-K, Ctrl-U, Ctrl-W, Alt-Backspace | the character under the cursor, the text to its end, the text to its start, or the word before it goes and the rest closes up (`PredictedOp::Cut`); blanks underlined as Backspace's | learned, one-row lines |
| Enter on a plain shell line | the cursor at the start of the next row (never judged) | visible epochs |

Cursor-only predictions change no cell. A wrong one is a correction: the buffer is dropped, the epoch and the withdrawal breaker are untouched. A wrong text prediction is withdrawn, starts a hidden epoch, and counts toward the breaker (4 in 10 s pause the pane for 15 s).

**The per-pane profile** (`predict/profile.rs`). Everything learned about a pane's program lives in one `Profile`, reset as a unit when the pane is resized or shows another kind of field (so nothing learned in an agent's box follows the pane into a shell):

- how the box wraps and grows, and where a line break puts the cursor (`WrapCalibration`), and what it draws typed text and hints in (`Look`);
- one word rule for every word-jump key and both directions: the subset of eight rules (four ways of telling words apart, forward to the end of the word or to the start of the next) consistent with every jump seen. A jump is predicted where the remaining rules agree and it stays within its row; where they differ the first rule's word is taken on trial (the buffer is `guessed`: provisional, unpainted until a frame agrees, dropped silently when one does not) and its frame narrows them. A key not seen either way yet, where another key was seen to jump, is tried the same way, so its second press already shows. A frame that contradicts all of them replaces them with the rules it fits; a key that moves nothing, or changes the text, is not a word jump;
- a closed table of effects, keyed by gesture and place: Up or Down inside the edge row or at the text's own edge (`Stay` or `RowEdge`), Ctrl-C or Esc Esc on a box holding text (`ClearBox`), and each cutting key on a line of text (`Cut`: a character, to the end, to the start, or a word with its own way of telling words, since bash's Ctrl-W and Alt-Backspace differ). Nothing is ever remembered as "moves the cursor by so much".

All of it comes through one bounded queue of observations: a key sent from a known cursor (the buffer's, or the frame's when nothing is in flight; or, for a key sent behind others, the cursor of the frame that shows just the key before it), looked at in the frame that shows that key applied and nothing after it (`PaneState::shows_just`: the frame of its own ack with nothing sent since, or with the next key sent at least `EXACT_GAP` = 100 ms later). A second key in flight does not disturb the first one's observation, and neither does a key release: a terminal that reports releases (kitty event types; Ghostty does) sends one after each press, an event of its own that is acked like any other and counts as nothing sent (`PaneState::key_at`). A wrong prediction forgets only what the failed keys relied on. One Esc always breaks the epoch for whatever key follows it, unless that key is the second Esc of a pair seen to clear the box.

**Which keys a frame shows.** A frame may show more keys than its ack names. Typed text tells how many (the line left of the cursor must end in what was typed); when exactly one count fits, the buffer built on that frame is certain. Keys that type nothing leave no trace: the count is certain only on the ack's own frame with the next key sent at least `EXACT_GAP` after the acked one. Otherwise the buffer is provisional (unpainted until a frame with typed text confirms it), and with no typed text in flight `unproven`: unpainted for as long as it lives, because a frame one key ahead agrees with a guess one key behind. So a held Backspace or arrow whose buffer is rebuilt mid-run (after an unwrap, an unknown key) is not painted again until the run pauses.

**Wrap knowledge from frames in passing.** Besides settled frames, two things are read from any frame, keys in flight or not (`WrapCalibration::glance`, `soft_wrap`): where the application leaves the cursor when a row fills (an empty new row under a full one, or the cursor parked behind the text at what one cell more is known to overflow), and a wrap seen as it happens (the box one row taller than in the frame before, with nothing but text typed since a frame that showed every other key), which gives word wrap and a close bound on the edge. That is what lets Backspace give a wrapped word back: it needs the exact edge and the fill cursor, and refuses (the buffer then counts as stopped at the edge, so a frame that shows the reflow drops it without a withdrawal) when either is unknown.

**The kept column.** `PaneState::column` is none after typing or a sideways key, the buffer's goal after a predicted Up or Down (kept across partial settles), and unknown after anything else. With it unknown, Up and Down between the rows of one text are merely not followed, and the frame that shows such a key, with the cursor short of its row's end, shows the column again.

**Outages.** Unconfirmed predictions are underlined once the link is silent past the ack timeout; after 2 s of silence (or 1 s past the timeout) typing into the pane is refused, neither shown nor sent, and the cursor is drawn as a red block. Unconfirmed Backspace blanks are underlined the same way.

**Server.** An echo-ack never names a surface revision older than the pane's runtime (`server_hooks.rs`): it is held while the live content differs from the committed one, for at most 5 s. Acks trail their key by 50 ms.

**Trace.** `HERDR_MOSH_TRACE` records every tap with a reason when it was not predicted or not shown (`hidden_epoch`, `unmodeled`, `edit_not_modeled`, `leaves_the_text`, `column_not_known`, `awaiting_confirmation`, `stopped_until_settled`, `keys_in_flight_not_modeled`, `unknown_text_after_cursor`, `no_cursor` with the styles around the cursor, `nothing_to_change`, `refused`, …) and the keys' shape (`keys`: code, modifiers, repeat count; a plain character is only `Char`). Typed text and screen text are never written. `HERDR_MOSH_PREDICT_TRACE` records frames for replay and does contain screen text.

**What the programs do** (live, Linux e2e, 2026-12-06/07):

| | bash | Claude Code 2.1.337 | Codex 0.174 | Antigravity 1.5.25 |
|---|---|---|---|---|
| box | none | two rules, `❯`, dim hint; painted cursor on the main screen or hardware cursor on the alternate one | band (terminal answers OSC 11) or unframed, bold `›`, dim hint | two rules, `>`, hint in a palette colour, not dim |
| a word is | letters and digits | letters and digits | letters, digits, `_`; a run of other marks too | letters, digits, `_` |
| word jump forward lands | end of the word | same | same | same |
| Up inside the first row | history | recalls the previous prompt | start of the row | nothing |
| Down inside the last row | history | nothing (history when browsing) | end of the row | nothing |
| Ctrl-C on text | signal | empties the box | empties the box | nothing |
| Esc Esc on text | nothing | empties the box | nothing | empties the box |

Backspace also crosses the rows of a shell line that wraps (the last cell of the row above goes). Typing into a row above the last one of a box leaves one cell of slack: that row may end in the blank the wrap fell on, which no frame shows. Typing into the middle of a wrapped shell line is not predicted, but no longer breaks the epoch.

A buffer that stopped at a key it could not model, judged against a frame while that key or a later one is still unacked, is withdrawn without being counted wrong: the frame may already show the key it does not hold. How far right the text reaches (typed blanks at its end do not show) is known only while every key is followed: a key that is not predicted, or one that clears or cuts, forgets it, so End goes no further than the text shown. It is kept between buffers for a one-row field only and dropped with any buffer that is withdrawn; within a buffer, an edit that changes the box's rows (an unwrap) leaves only the cursor to tell.

Where the cursor comes back to a cell it was on (Left, Left, Right), more than one prefix of the keys in flight fits a frame: only the shortest is settled, the rest is judged by later frames. Delete and Ctrl-K change the text and leave the cursor where it was: they are edits, not keys that did nothing.

**Not predicted:** a line break in the middle of the text; Backspace above the last row, or on a row the wrap of which is not known; a word jump across rows; clearing or cutting in a box of several rows; Up and Down on a shell line.

### 10.8 History of this section

Kept short on purpose: the rules below are gone, and are listed so that an old commit or note can be read.

- The cursor of a stopped buffer is frozen where it was (former §10.7); Enter's cursor guess (§10.8); server ack holding (§10.9); remembered prompts, first unframed-only with a cap of 4, then framed boxes too and a cap of 8 (§§10.10–10.15).
- Software cursors were first recognised by a swapped colour pair and by comparing neighbours, and hints by colour tables; all three were replaced by the box-first rule and learned looks (§§10.12–10.15).
- Line breaks were first predicted only in a box already showing two rows (§10.16), then learned per pane (§10.18).
- Up and Down at a box's edge always left the text (§10.18), then learned "to the row's start or end" (§10.19) and "nothing" (§10.21); an unknown kept column broke the epoch (§10.19) until §10.21.
- The ack's own frame was taken to show none of the keys sent after the acked one (§10.17); revoked for keys sent close behind it (§10.21).
- Word jumps had a rule set per key and direction and clearing keys three separate flags, each with its own pending slot that a second key in flight overwrote, all wiped by any cursor correction; a single Esc could be treated as a no-op (§10.21). Replaced by the profile, the one queue and the deferred Esc described above (review 4).
