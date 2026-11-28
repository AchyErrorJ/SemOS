//! M22 TUI — kernel-side multi-pane interface for the Claude agent.
//!
//! A Claude-Code-style terminal UI laid out over the M6 framebuffer using the
//! M7/M8 [`TtyConsole`](crate::tty::TtyConsole) panes. Three stacked regions:
//!
//! ```text
//!  ┌──────────────────────────────────────────────┐  status bar (accent bg):
//!  │ Semantic OS · Claude agent · <model> · <state>│  app/model/agent-state
//!  ├──────────────────────────────────────────────┤  ← divider
//!  │ ▸ you   Read /README and summarize.            │  transcript (scrollback):
//!  │ ● claude I'll read the file.                   │  role-coloured turns —
//!  │ ⚙ read_file {"path":"/README"}                 │  user / assistant /
//!  │ ↳ Semantic OS is a bare-metal kernel…          │  tool_use / tool_result
//!  │ ● claude Semantic OS is a bare-metal x86_64…   │
//!  ├──────────────────────────────────────────────┤  ← divider
//!  │ ›                                              │  prompt / input line
//!  └──────────────────────────────────────────────┘
//! ```
//!
//! It lives in the binary crate next to [`crate::agent`] because the agent
//! loop runs in kernel context (it needs the Phase-8 TLS transport, which is
//! not yet exposed to Ring 3 — the Ring-3 TUI wrapper is a later refactor).
//! The agent drives the panes as a turn unfolds: `set_status` while it thinks /
//! connects / runs a tool, `push_*` to append each turn to the transcript.
//!
//! Rendering uses `Aa::Sharp` (M7 1-bit scanline fill) so glyphs land in a
//! *solid* foreground colour with no blending — which also lets DEMO 50 verify
//! each role rendered in its exact colour by counting matching pixels.

use crate::font;
use crate::framebuffer::{self as fb, Color};
use crate::tty::{Aa, TtyConsole};

// ---- palette ---------------------------------------------------------------
const STATUS_BG: Color = fb::rgb(0x10, 0x18, 0x30); // deep blue chrome
const PROMPT_BG: Color = fb::rgb(0x14, 0x14, 0x1A); // near-black input strip
const TRANS_BG: Color = fb::rgb(0x00, 0x00, 0x00); // black transcript
const ACCENT: Color = fb::rgb(0x50, 0x70, 0xFF); // divider + app name
const FG: Color = fb::rgb(0xE0, 0xE0, 0xE0); // default text

const C_USER: Color = fb::rgb(0x40, 0xD0, 0xE0); // cyan
const C_ASSISTANT: Color = fb::rgb(0x60, 0xE0, 0x70); // green
const C_TOOL: Color = fb::rgb(0xE0, 0xC0, 0x40); // yellow
const C_RESULT: Color = fb::rgb(0xA0, 0xA0, 0xA0); // gray
const C_ERROR: Color = fb::rgb(0xE0, 0x50, 0x50); // red

/// A split-pane agent terminal over the framebuffer:
///
/// ```text
///  status bar  (full width)
///  ┌───────────────────────┬───────────────┐
///  │ conversation (left)   │ activity      │  middle row, side by side:
///  │ user / assistant turns│ tool_use /    │  what was said | what the
///  │                       │ tool_result   │  agent did
///  └───────────────────────┴───────────────┘
///  › prompt   (full width)
/// ```
pub enum ReadLineResult {
    Line(usize),
    Abort,
}

pub struct Tui {
    status: TtyConsole,
    transcript: TtyConsole, // left pane — the conversation
    activity: TtyConsole,   // right pane — tool calls + results
    prompt: TtyConsole,
    model: &'static str,
    // Geometry kept for chrome redraw + headless readback.
    x0: usize,
    w: usize,
    status_y: usize,
    status_h: usize,
    trans_y: usize,
    trans_h: usize,
    trans_w: usize, // left-pane width
    act_x: usize,   // right-pane left edge
    act_w: usize,   // right-pane width
    prompt_y: usize,
    prompt_h: usize,
    // Last activity-status beat (dedupe buffer for push_activity_status).
    last_status: [u8; 24],
    last_status_len: usize,
}

impl Tui {
    /// Lay the TUI out over the whole framebuffer for `model`: status bar at
    /// the top, prompt strip at the bottom, and the middle row (conversation
    /// left, activity right) filling everything in between. The caller clears
    /// the boot console first, so the TUI owns the screen. Returns `None` if
    /// there's no framebuffer.
    pub fn new(model: &'static str) -> Option<Self> {
        let (fbw, fbh) = fb::fb_dimensions();
        if fbw == 0 || fbh == 0 {
            return None;
        }

        let px = 18.0f32;
        let lh = font::line_height(px).max(px as usize + 2);
        let margin = 12usize;
        let gap = 8usize;
        let x0 = margin;
        let w = fbw.saturating_sub(2 * margin);

        let status_h = lh + 8;
        let prompt_h = lh + 8;

        // Full screen: status at the top margin, prompt pinned to the bottom,
        // middle row takes whatever is left.
        let status_y = margin;
        let prompt_y = fbh.saturating_sub(margin + prompt_h);
        let trans_y = status_y + status_h + gap;
        let trans_h = prompt_y.saturating_sub(trans_y + gap);

        // Split the middle row into a wider conversation pane (left) and a
        // narrower activity pane (right), separated by a vertical gap.
        let vgap = 14usize;
        let trans_w = (w * 62) / 100;
        let act_x = x0 + trans_w + vgap;
        let act_w = w.saturating_sub(trans_w + vgap);

        let status = TtyConsole::new(x0, status_y, w, status_h, px, FG, STATUS_BG);
        let transcript = TtyConsole::new(x0, trans_y, trans_w, trans_h, px, FG, TRANS_BG);
        let activity = TtyConsole::new(act_x, trans_y, act_w, trans_h, px, FG, TRANS_BG);
        let prompt = TtyConsole::new(x0, prompt_y, w, prompt_h, px, FG, PROMPT_BG);

        let mut tui = Self {
            status,
            transcript,
            activity,
            prompt,
            model,
            x0,
            w,
            status_y,
            status_h,
            trans_y,
            trans_h,
            trans_w,
            act_x,
            act_w,
            prompt_y,
            prompt_h,
            last_status: [0u8; 24],
            last_status_len: 0,
        };
        tui.draw_dividers();
        tui.set_status("ready");
        tui.set_prompt("");
        Some(tui)
    }

    /// Accent rules: horizontal under the status bar and above the prompt, plus
    /// a vertical rule between the conversation and activity panes.
    fn draw_dividers(&self) {
        let d1 = self.status_y + self.status_h + 2;
        let d2 = self.prompt_y.saturating_sub(4);
        fb::fb_fill_rect(self.x0, d1, self.w, 2, ACCENT);
        fb::fb_fill_rect(self.x0, d2, self.w, 2, ACCENT);
        // Vertical divider centred in the gap between the two panes.
        let vx = (self.x0 + self.trans_w + self.act_x) / 2;
        fb::fb_fill_rect(vx, self.trans_y, 2, self.trans_h, ACCENT);
    }

    /// Redraw the status bar: app name (accent) · model · agent state.
    /// The pane is exactly one line tall, so the state word is capped —
    /// a wrap would scroll the one-line region and garble the bar.
    pub fn set_status(&mut self, state: &str) {
        const STATE_MAX: usize = 32;
        let cut = if state.len() > STATE_MAX {
            state.char_indices().map(|(i, _)| i).take_while(|&i| i <= STATE_MAX).last().unwrap_or(0)
        } else {
            state.len()
        };
        self.status.clear();
        self.status.set_fg(ACCENT);
        self.status.write(Aa::Sharp, "Semantic OS");
        self.status.set_fg(C_RESULT);
        self.status.write(Aa::Sharp, " \u{b7} Claude agent \u{b7} ");
        self.status.set_fg(FG);
        self.status.write(Aa::Sharp, self.model);
        self.status.set_fg(C_RESULT);
        self.status.write(Aa::Sharp, " \u{b7} ");
        self.status.set_fg(C_ASSISTANT);
        self.status.write(Aa::Sharp, &state[..cut]);
    }

    /// Render the input line: `› ` prompt (accent) then the current edit text.
    pub fn set_prompt(&mut self, text: &str) {
        self.prompt.clear();
        self.prompt.set_fg(ACCENT);
        self.prompt.write(Aa::Sharp, "\u{203a} ");
        self.prompt.set_fg(FG);
        self.prompt.write(Aa::Sharp, text);
    }

    /// Render the in-progress edit line (`› ` + typed bytes + a caret) into the
    /// prompt pane. `text` is the cooked-mode `pend` snapshot (ASCII).
    fn render_prompt_edit(&mut self, text: &[u8], _cursor: usize) {
        self.prompt.clear();
        self.prompt.set_fg(ACCENT);
        self.prompt.write(Aa::Sharp, "\u{203a} ");
        self.prompt.set_fg(FG);
        if let Ok(s) = core::str::from_utf8(text) {
            self.prompt.write(Aa::Sharp, s);
        }
        self.prompt.set_fg(ACCENT);
        self.prompt.write(Aa::Sharp, "_"); // block caret
    }

    /// Echo the current uncommitted input line into the prompt pane (one shot).
    pub fn refresh_prompt(&mut self) {
        let mut pbuf = [0u8; 256];
        let (plen, cur) = crate::tty::peek_line(&mut pbuf);
        self.render_prompt_edit(&pbuf[..plen], cur);
    }

    /// Interactively read one line into `out`, echoing keystrokes into the
    /// prompt pane as they're typed. Pumps the USB keyboard (PS/2 is ISR-fed)
    /// and the cooked-mode line discipline (Backspace + arrow editing + history
    /// all work via `tty::input_push`), re-rendering the prompt only when the
    /// pending line changes. Returns the committed line length (newline
    /// stripped) once the user presses Enter, or `Abort` on Ctrl+C / Esc.
    pub fn read_line(&mut self, out: &mut [u8]) -> ReadLineResult {
        let mut pbuf = [0u8; 256];
        let mut last = [0u8; 256];
        let mut last_len = usize::MAX;
        let mut acc = 0usize;
        let mut dbuf = [0u8; 256];
        loop {
            if crate::keyboard::abort_requested()
                || crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed)
            {
                self.set_prompt("");
                return ReadLineResult::Abort;
            }
            crate::pump_keyboard();

            // Re-render the prompt only when the pending line changed.
            let (plen, cur) = crate::tty::peek_line(&mut pbuf);
            if plen != last_len || pbuf[..plen] != last[..plen] {
                self.render_prompt_edit(&pbuf[..plen], cur);
                last[..plen].copy_from_slice(&pbuf[..plen]);
                last_len = plen;
            }

            // Pull any committed bytes; a '\n' ends the line.
            let n = crate::tty::drain(&mut dbuf);
            for i in 0..n {
                let b = dbuf[i];
                if b == b'\n' {
                    self.set_prompt("");
                    return ReadLineResult::Line(acc);
                }
                if acc < out.len() {
                    out[acc] = b;
                    acc += 1;
                }
            }
            core::hint::spin_loop();
        }
    }

    /// Append a transcript line: coloured `label` then `text`, newline-terminated.
    fn push(&mut self, color: Color, label: &str, text: &str) {
        self.transcript.set_fg(color);
        self.transcript.write(Aa::Sharp, label);
        self.transcript.set_fg(FG);
        self.transcript.write(Aa::Sharp, text);
        self.transcript.write(Aa::Sharp, "\n");
    }

    /// A user turn.
    pub fn push_user(&mut self, text: &str) {
        self.push(C_USER, "\u{25b8} you  ", text);
    }

    /// An assistant text turn.
    pub fn push_assistant(&mut self, text: &str) {
        self.push(C_ASSISTANT, "\u{25cf} claude  ", text);
    }

    /// A tool invocation (name + input JSON, view-truncated) — rendered in the
    /// right-hand activity pane, in the tool colour. The JSON view is
    /// whitespace-collapsed and cut at 600 chars: a `write_file` call carries
    /// the whole file in `input_json`, and untruncated it flooded the narrow
    /// activity pane with dozens of wrapped lines per call (the on-hardware
    /// "streams superimposed" report). The model still sees the full JSON —
    /// this is only the view, same discipline as `push_tool_result`.
    pub fn push_tool_call(&mut self, name: &str, input_json: &str) {
        const MAX: usize = 600;
        self.activity.set_fg(C_TOOL);
        self.activity.write(Aa::Sharp, "\u{2699} ");
        self.activity.write(Aa::Sharp, name);
        self.activity.write(Aa::Sharp, "\n");
        self.activity.set_fg(FG);
        // Collapse whitespace runs (pretty-printed JSON has newlines+indent)
        // so one call is one flowing paragraph instead of a screenful.
        let mut written = 0usize;
        let mut pending_space = false;
        for (i, ch) in input_json.char_indices() {
            if i >= MAX {
                break;
            }
            if ch.is_whitespace() {
                pending_space = written > 0;
                continue;
            }
            if pending_space {
                self.activity.write(Aa::Sharp, " ");
                pending_space = false;
            }
            let mut buf = [0u8; 4];
            self.activity.write(Aa::Sharp, ch.encode_utf8(&mut buf) as &str);
            written += 1;
        }
        if input_json.len() > MAX {
            self.activity.write(Aa::Sharp, " \u{2026}");
        }
        self.activity.write(Aa::Sharp, "\n");
    }

    /// The result fed back to the model — right-hand activity pane. Truncated
    /// to a few lines' worth (600 chars) so a big file read doesn't flood the
    /// stream; the full text still goes to the model, this is only the view.
    pub fn push_tool_result(&mut self, text: &str) {
        const MAX: usize = 600;
        // Cut at a char boundary — a raw byte slice could split a multi-byte
        // UTF-8 char and panic.
        let cut = if text.len() > MAX {
            text.char_indices().map(|(i, _)| i).take_while(|&i| i <= MAX).last().unwrap_or(0)
        } else {
            text.len()
        };
        let shown = &text[..cut];
        self.activity.set_fg(C_RESULT);
        self.activity.write(Aa::Sharp, "\u{21b3} result\n");
        self.activity.set_fg(FG);
        self.activity.write(Aa::Sharp, shown);
        if text.len() > cut {
            self.activity.write(Aa::Sharp, " \u{2026}");
        }
        self.activity.write(Aa::Sharp, "\n");
    }

    /// A status beat (`connecting`, `thinking`, a tool name) — right-hand
    /// activity pane, dim, so the stream shows what the agent is doing between
    /// tool calls. Consecutive repeats of the same status are coalesced —
    /// `run_agent` emits "thinking" once per turn and the tool name around
    /// every call, and uncoalesced they buried the activity pane in a scroll
    /// of identical `… thinking` lines.
    pub fn push_activity_status(&mut self, status: &str) {
        let bytes = status.as_bytes();
        let keep = bytes.len().min(self.last_status.len());
        if self.last_status_len == keep && self.last_status[..keep] == bytes[..keep] {
            return;
        }
        self.last_status[..keep].copy_from_slice(&bytes[..keep]);
        self.last_status_len = keep;
        self.activity.set_fg(C_RESULT);
        self.activity.write(Aa::Sharp, "\u{2026} ");
        self.activity.write(Aa::Sharp, status);
        self.activity.write(Aa::Sharp, "\n");
    }

    /// A system / error notice.
    pub fn push_error(&mut self, text: &str) {
        self.push(C_ERROR, "\u{2715} ", text);
    }

    /// Scroll the transcript back/forward through retained history.
    pub fn scroll_to(&mut self, top: usize) {
        self.transcript.show_scrollback(top);
    }

    /// `(x, y, w, h)` of each pane — for headless pixel-readback validation.
    pub fn status_rect(&self) -> (usize, usize, usize, usize) {
        (self.x0, self.status_y, self.w, self.status_h)
    }
    pub fn transcript_rect(&self) -> (usize, usize, usize, usize) {
        (self.x0, self.trans_y, self.trans_w, self.trans_h)
    }
    pub fn activity_rect(&self) -> (usize, usize, usize, usize) {
        (self.act_x, self.trans_y, self.act_w, self.trans_h)
    }
    pub fn prompt_rect(&self) -> (usize, usize, usize, usize) {
        (self.x0, self.prompt_y, self.w, self.prompt_h)
    }

    /// Cursor baselines per pane — the headless stress demo measures how far
    /// a write advanced the cursor to assert view-truncation works.
    pub fn activity_baseline(&self) -> usize {
        self.activity.cursor_baseline()
    }
    pub fn transcript_baseline(&self) -> usize {
        self.transcript.cursor_baseline()
    }
}

/// Count pixels in region `(x,y,w,h)` that exactly equal `color` (Sharp glyphs
/// fill in solid fg, so a non-zero count proves text rendered in that colour).
pub fn count_color(x: usize, y: usize, w: usize, h: usize, color: Color) -> usize {
    let (fbw, fbh) = fb::fb_dimensions();
    let x1 = (x + w).min(fbw);
    let y1 = (y + h).min(fbh);
    let mut n = 0;
    let mut yy = y;
    while yy < y1 {
        let mut xx = x;
        while xx < x1 {
            if fb::fb_read_pixel(xx, yy) == color {
                n += 1;
            }
            xx += 1;
        }
        yy += 1;
    }
    n
}

/// Count pixels in region `(x,y,w,h)` that differ from `bg` (any rendered ink).
pub fn count_non_bg(x: usize, y: usize, w: usize, h: usize, bg: Color) -> usize {
    let (fbw, fbh) = fb::fb_dimensions();
    let x1 = (x + w).min(fbw);
    let y1 = (y + h).min(fbh);
    let mut n = 0;
    let mut yy = y;
    while yy < y1 {
        let mut xx = x;
        while xx < x1 {
            if fb::fb_read_pixel(xx, yy) != bg {
                n += 1;
            }
            xx += 1;
        }
        yy += 1;
    }
    n
}

/// The role colours, exported so a demo can assert each one rendered.
pub const ROLE_COLORS: [Color; 4] = [C_USER, C_ASSISTANT, C_TOOL, C_RESULT];
/// The default text colour — scrollback redraws are monochrome FG (the
/// console redraws with its current pen, not per-line colours), so spill
/// tests must count FG ink, not role colours, after a `scroll_to`.
pub const FG_C: Color = FG;
pub const TRANSCRIPT_BG: Color = TRANS_BG;
pub const STATUS_BG_C: Color = STATUS_BG;
pub const PROMPT_BG_C: Color = PROMPT_BG;
/// The divider/chrome accent — the stress demo asserts pane scroll/wrap never
/// overwrote the divider columns.
pub const ACCENT_C: Color = ACCENT;
