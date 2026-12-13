//! Streaming markdown rendering for the assistant dialogue (GRILLING 7.1–7.5).
//!
//! The assistant's text arrives as streaming deltas, so the renderer must cope
//! with incomplete markdown (an unclosed code fence, half-written emphasis).
//! Protocol: on every delta the whole text is re-rendered; the lines that are
//! unchanged since the previous render form the **stable prefix** — emitted
//! once, append-only, scroll-safe. The changed suffix (the open block: a
//! paragraph being extended, a fence not yet closed, a list still growing) is
//! redrawn with cursor-up + erase-to-end-of-screen. Because closed blocks never
//! change retroactively, the prefix only ever grows — a retroactive change
//! (setext promotion, a lazy continuation, emphasis closing) either lives
//! inside the redrawn suffix or moves the boundary, and the line diff absorbs
//! both.
//!
//! Styling scope (GRILLING 7.2): headings bold + accent, emphasis bold/italic,
//! inline code reverse video, links underlined, lists with bullets + indent,
//! blockquotes dimmed with a bar, rules dimmed. **Code blocks render plain**
//! (syntax highlighting deferred — syntect is a heavy dependency); **GFM tables
//! are deferred** (they need an extension and an AST model) — table source
//! renders as plain text. Inline HTML tags are dropped (a terminal cannot show
//! them; the text between the tags is kept).
//!
//! Rendering is active only when stdout is a terminal, `NO_COLOR` is unset and
//! `--no-markdown` was not passed (GRILLING 7.4); piped output stays plain.
//! Soft breaks are preserved as line breaks (no paragraph reflow) and every
//! emitted line is word-wrapped at the terminal width, so no line ever exceeds
//! the width and the cursor accounting for the redraw stays correct (7.3).

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use unicode_width::UnicodeWidthChar;

/// Style bits of a rendered segment.
const BOLD: u8 = 1 << 0;
const ITALIC: u8 = 1 << 1;
/// Inline code (reverse video).
const REVERSE: u8 = 1 << 2;
/// Link text.
const UNDERLINE: u8 = 1 << 3;
/// Blockquote content, images, rules.
const DIM: u8 = 1 << 4;
/// Heading accent (bold + color).
const HEADING: u8 = 1 << 5;

/// The result of a one-shot render: the physical lines, without trailing
/// newlines, each at most `width` display columns (GRILLING 7.3).
pub struct Output {
    pub lines: Vec<String>,
}

/// Renders markdown to terminal lines. `styled` selects ANSI styling; when
/// false the output is plain text (no escape sequences at all).
pub fn render(text: &str, width: usize, styled: bool) -> Output {
    let mut r = Renderer {
        width: width.max(1),
        styled,
        lines: Vec::new(),
        depth: 0,
        quote_depth: 0,
        heading_bits: 0,
        inline: Vec::new(),
        lists: Vec::new(),
        items: Vec::new(),
        segs: Vec::new(),
        in_code: false,
        in_html: false,
        pending_code: String::new(),
        pending_html: String::new(),
    };
    r.run(text);
    Output { lines: r.lines }
}

/// An open list (GRILLING 7.2: bullets + indent).
struct ListCtx {
    /// `Some(n)` for an ordered list starting at `n`.
    ordered: Option<u64>,
    /// The number the next item gets.
    next: u64,
}

/// An open list item: its marker and the columns its content spans.
struct ItemCtx {
    marker: String,
    /// Column where the marker starts (nesting indent).
    prefix_indent: usize,
    /// Column where the item's content starts (= `prefix_indent` + marker
    /// width); continuation lines align here.
    cont_indent: usize,
    /// Whether the marker has been emitted for this item.
    marker_used: bool,
}

struct Renderer {
    width: usize,
    styled: bool,
    /// The rendered physical lines.
    lines: Vec<String>,
    /// Block nesting depth (0 = top level); a blank line separates
    /// consecutive top-level blocks.
    depth: usize,
    /// Blockquote nesting (drives the `│ ` bar and dimming).
    quote_depth: usize,
    /// Style bits applied to all inline content of the open heading.
    heading_bits: u8,
    /// Stack of open inline style bits (emphasis, links, images).
    inline: Vec<u8>,
    lists: Vec<ListCtx>,
    items: Vec<ItemCtx>,
    /// Segments of the physical line being built.
    segs: Vec<(u8, String)>,
    /// Inside a code block: text goes to `pending_code`, rendered plain.
    in_code: bool,
    /// Inside an HTML block: `Html` events go to `pending_html`.
    in_html: bool,
    /// Partial line of an open code block / HTML block (streaming: an unclosed
    /// fence renders its content as it arrives).
    pending_code: String,
    pending_html: String,
}

impl Renderer {
    fn run(&mut self, text: &str) {
        for event in Parser::new_ext(text, Options::empty()) {
            match event {
                Event::Start(Tag::Paragraph) => self.start_block(),
                Event::Start(Tag::Heading { .. }) => {
                    self.start_block();
                    self.heading_bits = HEADING;
                }
                Event::Start(Tag::CodeBlock(_)) => {
                    self.start_block();
                    self.in_code = true;
                }
                Event::Start(Tag::HtmlBlock) => {
                    self.start_block();
                    self.in_html = true;
                }
                Event::Start(Tag::BlockQuote(_)) => {
                    self.start_block();
                    self.quote_depth += 1;
                }
                Event::Start(Tag::List(start)) => {
                    self.flush();
                    if self.depth == 0 {
                        self.separator();
                    }
                    self.depth += 1;
                    self.lists
                        .push(ListCtx { ordered: start, next: start.unwrap_or(1) });
                }
                Event::Start(Tag::Item) => {
                    self.flush();
                    self.depth += 1;
                    let parent = self.items.last().map(|i| i.cont_indent).unwrap_or(0);
                    let (marker, marker_w) = match self.lists.last_mut() {
                        Some(ctx) if ctx.ordered.is_some() => {
                            let m = format!("{}. ", ctx.next);
                            ctx.next += 1;
                            let w = disp_width(&m);
                            (m, w)
                        }
                        _ => ("• ".to_string(), 2),
                    };
                    self.items.push(ItemCtx {
                        marker,
                        prefix_indent: parent,
                        cont_indent: parent + marker_w,
                        marker_used: false,
                    });
                }
                Event::Start(Tag::Strong) => self.inline.push(BOLD),
                Event::Start(Tag::Emphasis) => self.inline.push(ITALIC),
                Event::Start(Tag::Link { .. }) => self.inline.push(UNDERLINE),
                Event::Start(Tag::Image { .. }) => self.inline.push(DIM),
                Event::End(TagEnd::Paragraph) => {
                    self.depth -= 1;
                    self.flush();
                }
                Event::End(TagEnd::Heading(_)) => {
                    self.depth -= 1;
                    self.heading_bits = 0;
                    self.flush();
                }
                Event::End(TagEnd::CodeBlock) => {
                    self.depth -= 1;
                    self.in_code = false;
                    if !self.pending_code.is_empty() {
                        let line = std::mem::take(&mut self.pending_code);
                        self.push_raw_line(&line);
                    }
                }
                Event::End(TagEnd::HtmlBlock) => {
                    self.depth -= 1;
                    self.in_html = false;
                    if !self.pending_html.is_empty() {
                        let line = std::mem::take(&mut self.pending_html);
                        self.push_raw_line(&line);
                    }
                }
                Event::End(TagEnd::BlockQuote(_)) => {
                    self.depth -= 1;
                    self.quote_depth -= 1;
                    self.flush();
                }
                Event::End(TagEnd::List(_)) => {
                    self.depth -= 1;
                    self.lists.pop();
                }
                Event::End(TagEnd::Item) => {
                    self.flush();
                    self.depth -= 1;
                    self.items.pop();
                }
                Event::End(TagEnd::Strong) => self.pop_inline(BOLD),
                Event::End(TagEnd::Emphasis) => self.pop_inline(ITALIC),
                Event::End(TagEnd::Link) => self.pop_inline(UNDERLINE),
                Event::End(TagEnd::Image) => self.pop_inline(DIM),
                Event::Text(t) => {
                    if self.in_code {
                        self.pending_code.push_str(&t);
                        let lines = take_complete_lines(&mut self.pending_code);
                        for line in lines {
                            self.push_raw_line(&line);
                        }
                    } else if self.in_html {
                        self.pending_html.push_str(&t);
                    } else {
                        let style = self.ctx_style();
                        self.segs.push((style, t.to_string()));
                    }
                }
                Event::Code(c) => {
                    let style = self.ctx_style() | REVERSE;
                    self.segs.push((style, c.to_string()));
                }
                // Html block lines include their newline (pulldown-cmark).
                Event::Html(h) => {
                    self.pending_html.push_str(&h);
                    let lines = take_complete_lines(&mut self.pending_html);
                    for line in lines {
                        self.push_raw_line(&line);
                    }
                }
                // Inline HTML tags are dropped: a terminal cannot show them and
                // the text between the tags is kept (GRILLING 7.2 scope).
                Event::InlineHtml(_) => {}
                // Soft breaks are preserved as line breaks (GRILLING 7.3).
                Event::SoftBreak | Event::HardBreak => self.flush(),
                Event::Rule => {
                    self.flush();
                    if self.depth == 0 {
                        self.separator();
                    }
                    let bar = self.quote_bar();
                    let w = self.width.saturating_sub(self.quote_depth * 2).max(1);
                    self.lines.push(format!("{bar}{}", dim(&"─".repeat(w), self.styled)));
                }
                // Extension-only events (tables, footnotes, math, strikethrough)
                // are not emitted with `Options::empty()`; anything unexpected
                // is ignored rather than crashing the dialogue.
                _ => {}
            }
        }
        self.flush();
        // An unclosed fence / HTML block at end of input still renders its
        // partial line (streaming: the block is still open).
        if !self.pending_code.is_empty() {
            let line = std::mem::take(&mut self.pending_code);
            self.push_raw_line(&line);
        }
        if !self.pending_html.is_empty() {
            let line = std::mem::take(&mut self.pending_html);
            self.push_raw_line(&line);
        }
    }

    /// Starts a top-level-or-nested block: flush pending content, separate
    /// top-level blocks with a blank line, enter the block.
    fn start_block(&mut self) {
        self.flush();
        if self.depth == 0 {
            self.separator();
        }
        self.depth += 1;
    }

    /// A blank line between consecutive top-level blocks.
    fn separator(&mut self) {
        if !self.lines.is_empty() {
            self.lines.push(String::new());
        }
    }

    fn pop_inline(&mut self, bit: u8) {
        if self.inline.last() == Some(&bit) {
            self.inline.pop();
        }
    }

    /// The style bits from the current context (inline stack, heading, quote).
    fn ctx_style(&self) -> u8 {
        let mut s = self.inline.iter().fold(0u8, |acc, &b| acc | b);
        s |= self.heading_bits;
        if self.quote_depth > 0 {
            s |= DIM;
        }
        s
    }

    fn quote_bar(&self) -> String {
        if self.quote_depth > 0 {
            dim(&"│ ".repeat(self.quote_depth), self.styled)
        } else {
            String::new()
        }
    }

    /// Emits the accumulated segments as physical lines (word-wrapped at the
    /// available width), applying the open list item's marker to the first
    /// line and aligning continuation lines under the content.
    fn flush(&mut self) {
        let item = self.items.last();
        let has_marker = item.map(|i| !i.marker_used).unwrap_or(false);
        if self.segs.is_empty() && !has_marker {
            return;
        }
        let quote_w = self.quote_depth * 2;
        let (marker, prefix_indent, cont_indent) = match item {
            Some(i) => (i.marker.clone(), i.prefix_indent, i.cont_indent),
            None => (String::new(), 0, 0),
        };
        let marker_w = if has_marker { disp_width(&marker) } else { 0 };
        let first_indent = if has_marker { prefix_indent } else { cont_indent };
        let avail = self.width.saturating_sub(quote_w + first_indent + marker_w).max(1);
        let phys = wrap_segs(&self.segs, avail);
        let bar = self.quote_bar();
        for (i, p) in phys.into_iter().enumerate() {
            let mut line = bar.clone();
            if i == 0 {
                line.push_str(&" ".repeat(first_indent));
                if has_marker {
                    line.push_str(&marker);
                }
            } else {
                line.push_str(&" ".repeat(cont_indent));
            }
            line.push_str(&serialize(&p, self.styled));
            self.lines.push(line);
        }
        self.segs.clear();
        if has_marker {
            if let Some(i) = self.items.last_mut() {
                i.marker_used = true;
            }
        }
    }

    /// Emits one complete line of a code / HTML block: plain, hard-split at
    /// the available width (the width invariant must hold for the cursor
    /// accounting; code is never word-wrapped or styled).
    fn push_raw_line(&mut self, text: &str) {
        let avail = self.width.saturating_sub(self.quote_depth * 2).max(1);
        let bar = self.quote_bar();
        if text.is_empty() {
            self.lines.push(bar);
            return;
        }
        let mut chunk = String::new();
        let mut cw = 0usize;
        for ch in text.chars() {
            let chw = disp_char(ch);
            if cw + chw > avail && !chunk.is_empty() {
                self.lines.push(format!("{bar}{chunk}"));
                chunk.clear();
                cw = 0;
            }
            chunk.push(ch);
            cw += chw;
        }
        if !chunk.is_empty() {
            self.lines.push(format!("{bar}{chunk}"));
        }
    }

}

/// Moves complete `\n`-terminated lines out of a pending buffer (a partial
/// line waits for more input or the block end).
fn take_complete_lines(pending: &mut String) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(nl) = pending.find('\n') {
        let mut line: String = pending.drain(..=nl).collect();
        if line.ends_with('\n') {
            line.pop();
        }
        out.push(line);
    }
    out
}

fn disp_char(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(1)
}

fn disp_width(s: &str) -> usize {
    s.chars().map(disp_char).sum()
}

/// Wraps styled segments into physical lines of at most `avail` columns:
/// word-wrapped, long words hard-split, leading/trailing spaces dropped
/// (GRILLING 7.3 — no line ever exceeds the width).
fn wrap_segs(segs: &[(u8, String)], avail: usize) -> Vec<Vec<(u8, String)>> {
    let mut out: Vec<Vec<(u8, String)>> = Vec::new();
    let mut cur: Vec<(u8, String)> = Vec::new();
    let mut cur_w = 0usize;
    let mut space_w = 0usize; // pending spaces, dropped when the line breaks
    // The style of the pending spaces: they belong to the segment they were
    // scanned from, not to the word that follows them.
    let mut space_style = 0u8;

    for (style, text) in segs {
        for (is_space, tok) in scan_tokens(text) {
            let w = disp_width(tok);
            if is_space {
                // Leading spaces (an empty line) are dropped.
                if !cur.is_empty() || space_w > 0 {
                    space_w += w;
                    space_style = *style;
                }
                continue;
            }
            if cur_w + space_w + w > avail && (!cur.is_empty() || space_w > 0) {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    cur_w = 0;
                }
                space_w = 0;
            }
            if space_w > 0 {
                cur.push((space_style, " ".repeat(space_w)));
                cur_w += space_w;
                space_w = 0;
            }
            if w > avail {
                // A word wider than the line: hard-split it, each chunk on its
                // own line.
                let mut first = true;
                for chunk in hard_chunks(tok, avail) {
                    if !first && !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                    cur_w += disp_width(&chunk);
                    cur.push((*style, chunk));
                    first = false;
                }
            } else {
                cur.push((*style, tok.to_string()));
                cur_w += w;
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        out.push(Vec::new());
    }
    out
}

/// Splits text into runs of spaces and non-spaces (ASCII spaces only; other
/// whitespace stays inside words).
fn scan_tokens(text: &str) -> Vec<(bool, &str)> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let space = b[i] == b' ';
        while i < b.len() && (b[i] == b' ') == space {
            i += 1;
        }
        out.push((space, &text[start..i]));
    }
    out
}

/// Splits a word into chunks of at most `avail` display columns.
fn hard_chunks(word: &str, avail: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut chunk = String::new();
    let mut cw = 0usize;
    for ch in word.chars() {
        let chw = disp_char(ch);
        if cw + chw > avail && !chunk.is_empty() {
            chunks.push(std::mem::take(&mut chunk));
            cw = 0;
        }
        chunk.push(ch);
        cw += chw;
    }
    if !chunk.is_empty() {
        chunks.push(chunk);
    }
    chunks
}

/// Serializes styled segments to a line: each styled segment is wrapped in its
/// escape codes and reset; unstyled segments (code blocks) stay plain even
/// when `styled` is true (GRILLING 7.2).
fn serialize(segs: &[(u8, String)], styled: bool) -> String {
    let mut s = String::new();
    for (style, text) in segs {
        if text.is_empty() {
            continue;
        }
        let mut style = *style;
        // A reverse-video space renders as a solid block; keep the spaces of an
        // inline code span (and any stray reverse-styled space) normal — the
        // code words around them stay reversed.
        if style & REVERSE != 0 && text.trim().is_empty() {
            style &= !REVERSE;
        }
        if !styled || style == 0 {
            s.push_str(text);
            continue;
        }
        if style & HEADING != 0 {
            s.push_str("\x1b[1;36m");
        }
        if style & BOLD != 0 {
            s.push_str("\x1b[1m");
        }
        if style & ITALIC != 0 {
            s.push_str("\x1b[3m");
        }
        if style & REVERSE != 0 {
            s.push_str("\x1b[7m");
        }
        if style & UNDERLINE != 0 {
            s.push_str("\x1b[4m");
        }
        if style & DIM != 0 {
            s.push_str("\x1b[2m");
        }
        s.push_str(text);
        s.push_str("\x1b[0m");
    }
    s
}

fn dim(text: &str, styled: bool) -> String {
    if styled && !text.is_empty() {
        format!("\x1b[2m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

/// Whether streaming markdown rendering is active (GRILLING 7.4): stdout is a
/// terminal, `NO_COLOR` is unset, and `--no-markdown` was not passed. Piped
/// output and files stay plain — the e2e suite is unaffected.
pub fn active(no_markdown: bool) -> bool {
    use std::io::IsTerminal;
    !no_markdown
        && std::env::var_os("NO_COLOR").is_none()
        && std::io::stdout().is_terminal()
}

/// The current terminal width in columns (80 when unknown).
pub fn terminal_width() -> usize {
    terminal_size::terminal_size().map(|(w, _)| usize::from(w.0)).unwrap_or(80)
}

/// The streaming renderer (GRILLING 7.1). Deltas are fed in; on every feed the
/// whole text is re-rendered and the writes needed to bring the screen to the
/// new state are appended to the caller's buffer (the caller flushes stdout).
///
/// The stable prefix is computed by diffing consecutive renders: the lines
/// that are unchanged are already on screen and are kept (append-only,
/// scroll-safe); from the first changed line the screen is erased to
/// end-of-screen and the new lines are written. Because closed blocks never
/// change retroactively, the kept prefix only grows; a retroactive change
/// (setext promotion, emphasis closing) simply moves the diff boundary.
pub struct Stream {
    text: String,
    width: usize,
    styled: bool,
    /// The lines currently on screen (the previous render), for the diff.
    shown: Vec<String>,
    /// Whether anything has been emitted yet.
    started: bool,
}

impl Stream {
    pub fn new(width: usize, styled: bool) -> Self {
        Self {
            text: String::new(),
            width: width.max(1),
            styled,
            shown: Vec::new(),
            started: false,
        }
    }

    /// Feeds a delta; appends the terminal writes needed to show the current
    /// state to `out`.
    pub fn feed(&mut self, delta: &str, out: &mut String) {
        if delta.is_empty() {
            return;
        }
        self.text.push_str(delta);
        let r = render(&self.text, self.width, self.styled);
        if r.lines.is_empty() {
            return;
        }
        if !self.started {
            // Erase stale content below the start row, then emit everything.
            out.push_str("\x1b[J");
            for line in &r.lines {
                out.push_str(line);
                out.push('\n');
            }
            self.shown = r.lines;
            self.started = true;
            return;
        }
        // Diff against what is on screen; keep the unchanged prefix.
        let mut common = 0;
        while common < self.shown.len() && common < r.lines.len() && self.shown[common] == r.lines[common] {
            common += 1;
        }
        if self.shown.len() > common {
            // Move up to the first changed row.
            let up = self.shown.len() - common;
            out.push_str(&format!("\x1b[{up}A"));
        }
        // Erase the changed rows and everything below, then write the new tail.
        out.push_str("\x1b[J");
        for line in &r.lines[common..] {
            out.push_str(line);
            out.push('\n');
        }
        self.shown = r.lines;
    }

    /// Ends the message and resets the renderer for the next one. The last
    /// emitted line already ends with a newline, so nothing is written.
    pub fn finish(&mut self) {
        self.text.clear();
        self.shown.clear();
        self.started = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal terminal simulator: replays the writes `Stream::feed` emits
    /// (plain text, `\r`, `\n`, cursor-up `ESC[{n}A`, down `ESC[{n}B`,
    /// erase-line `ESC[2K`, erase-to-end-of-screen `ESC[J`) and tracks the
    /// visible screen, so tests can assert what a user would see.
    struct VTerm {
        rows: Vec<String>,
        row: usize,
        col: usize,
    }

    impl VTerm {
        fn new() -> Self {
            Self { rows: vec![String::new()], row: 0, col: 0 }
        }

        fn write(&mut self, s: &str) {
            let mut chars = s.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '\n' => {
                        self.row += 1;
                        self.col = 0;
                        if self.row >= self.rows.len() {
                            self.rows.push(String::new());
                        }
                    }
                    '\r' => self.col = 0,
                    '\x1b' => {
                        if chars.next() != Some('[') {
                            continue;
                        }
                        // CSI parameter bytes are digits and `;` (e.g. the `1;36`
                        // in `\x1b[1;36m`); the final byte is a letter.
                        let mut params = String::new();
                        while matches!(chars.peek(), Some(c) if c.is_ascii_digit() || *c == ';') {
                            params.push(chars.next().unwrap());
                        }
                        match chars.next() {
                            Some('A') => {
                                let n: usize = params.parse().unwrap_or(1);
                                self.row = self.row.saturating_sub(n);
                            }
                            Some('B') => {
                                let n: usize = params.parse().unwrap_or(1);
                                self.row += n;
                                while self.row >= self.rows.len() {
                                    self.rows.push(String::new());
                                }
                            }
                            Some('K') => self.rows[self.row].clear(),
                            Some('J') => {
                                // Erase from the cursor to end of screen.
                                let keep: String =
                                    self.rows[self.row].chars().take(self.col).collect();
                                self.rows[self.row] = keep;
                                for r in self.rows.iter_mut().skip(self.row + 1) {
                                    r.clear();
                                }
                            }
                            _ => {} // SGR (`m`) and anything else: no visible effect
                        }
                    }
                    _ => {
                        let row = &mut self.rows[self.row];
                        let count = row.chars().count();
                        if self.col > count {
                            row.push_str(&" ".repeat(self.col - count));
                        }
                        let mut it = row.chars();
                        let prefix: String = it.by_ref().take(self.col).collect();
                        let rest: String = it.collect();
                        *row = format!("{prefix}{c}{rest}");
                        self.col += 1;
                    }
                }
            }
        }

        /// The visible screen: ANSI stripped, trailing empty rows trimmed.
        fn visible(&self) -> Vec<String> {
            let mut rows: Vec<String> = self.rows.iter().map(|r| strip_ansi(r)).collect();
            while rows.last().map(|r| r.is_empty()).unwrap_or(false) {
                rows.pop();
            }
            rows
        }
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Feeds `md` to a `Stream` one character at a time, replaying the writes
    /// through a `VTerm`; returns the visible screen.
    fn stream_screen(md: &str, width: usize, styled: bool) -> Vec<String> {
        let mut stream = Stream::new(width, styled);
        let mut vt = VTerm::new();
        for ch in md.chars() {
            let mut buf = String::new();
            stream.feed(&ch.to_string(), &mut buf);
            vt.write(&buf);
        }
        stream.finish();
        vt.visible()
    }

    /// The strongest protocol test: streaming char-by-char must end on exactly
    /// the one-shot render (the stable prefix is never corrupted). Both sides
    /// are ANSI-stripped (the simulator's `visible()` strips) and trailing
    /// blank rows are trimmed.
    fn assert_stream_matches_one_shot(md: &str, width: usize, styled: bool) {
        let one = render(md, width, styled);
        let mut expected: Vec<String> = one.lines.iter().map(|l| strip_ansi(l)).collect();
        while expected.last().map(|l| l.is_empty()).unwrap_or(false) {
            expected.pop();
        }
        let streamed = stream_screen(md, width, styled);
        assert_eq!(
            streamed, expected,
            "streaming result differs from one-shot render for {md:?}"
        );
    }

    // ---- styling scope (GRILLING 7.2) ----

    #[test]
    fn headings_are_bold_and_accented() {
        let out = render("# Hi", 40, true);
        assert_eq!(out.lines.len(), 1);
        assert!(out.lines[0].contains("\x1b[1;36m"), "missing heading accent");
        assert!(out.lines[0].contains("Hi"));
        // Plain mode: no escapes at all.
        let plain = render("# Hi", 40, false);
        assert_eq!(plain.lines, vec!["Hi".to_string()]);
    }

    #[test]
    fn emphasis_strong_code_link_styles() {
        let out = render("**b** *i* `c` [t](u)", 40, true);
        let line = &out.lines[0];
        assert!(line.contains("\x1b[1m"), "missing bold");
        assert!(line.contains("\x1b[3m"), "missing italic");
        assert!(line.contains("\x1b[7m"), "missing reverse (inline code)");
        assert!(line.contains("\x1b[4m"), "missing underline (link)");
        let plain = render("**b** *i* `c` [t](u)", 40, false);
        assert_eq!(plain.lines, vec!["b i c t".to_string()]);
    }

    #[test]
    fn lists_render_with_bullets() {
        let out = render("- a\n- b", 40, false);
        assert_eq!(out.lines, vec!["• a".to_string(), "• b".to_string()]);
    }

    #[test]
    fn ordered_lists_keep_their_numbers() {
        let out = render("3. a\n4. b", 40, false);
        assert_eq!(out.lines, vec!["3. a".to_string(), "4. b".to_string()]);
        let out = render("1. a\n2. b", 40, false);
        assert_eq!(out.lines, vec!["1. a".to_string(), "2. b".to_string()]);
    }

    #[test]
    fn nested_lists_indent() {
        let out = render("- outer\n  - inner\n- two", 40, false);
        assert_eq!(
            out.lines,
            vec!["• outer".to_string(), "  • inner".to_string(), "• two".to_string()]
        );
    }

    #[test]
    fn blockquote_gets_a_bar_and_dimming() {
        let plain = render("> q", 40, false);
        assert_eq!(plain.lines, vec!["│ q".to_string()]);
        let styled = render("> q", 40, true);
        assert!(styled.lines[0].contains("\x1b[2m"), "missing dim");
        assert_eq!(strip_ansi(&styled.lines[0]), "│ q");
    }

    #[test]
    fn rule_is_dim_and_full_width() {
        let out = render("---", 10, false);
        assert_eq!(out.lines, vec!["─".repeat(10)]);
        let styled = render("---", 10, true);
        assert!(styled.lines[0].starts_with("\x1b[2m"));
    }

    #[test]
    fn code_blocks_render_plain() {
        let out = render("```rust\nlet x = 1;\n```", 40, true);
        assert_eq!(out.lines, vec!["let x = 1;".to_string()]);
        assert!(
            !out.lines[0].contains('\x1b'),
            "code block must be plain even when styled"
        );
    }

    #[test]
    fn inline_code_spaces_are_not_reversed() {
        // A reverse-video space renders as a solid block; the spaces of an
        // inline code span must stay normal while the code words stay reversed.
        let out = render("`code span`", 40, true);
        let line = &out.lines[0];
        assert_eq!(strip_ansi(line), "code span");
        assert!(line.contains("\x1b[7mcode\x1b[0m"), "code word not reversed");
        assert!(line.contains("\x1b[7mspan\x1b[0m"), "span word not reversed");
        assert!(
            !line.contains("\x1b[7m "),
            "a reverse-video space would render as a block: {line:?}"
        );
        // A space before a code span keeps its own (unstyled) style too.
        let out = render("see `x`", 40, true);
        assert!(!out.lines[0].contains("\x1b[7m "), "stray reverse space");
    }

    #[test]
    fn reference_links_resolve_against_prefix_definitions() {
        let out = render("[r]: http://x\n\nsee [r]", 40, false);
        assert_eq!(out.lines, vec!["see r".to_string()]);
    }

    // ---- line handling (GRILLING 7.3) ----

    #[test]
    fn soft_breaks_preserve_lines() {
        let out = render("aa\nbb", 40, false);
        assert_eq!(out.lines, vec!["aa".to_string(), "bb".to_string()]);
    }

    #[test]
    fn hard_break_splits_line() {
        let out = render("aa  \nbb", 40, false);
        assert_eq!(out.lines, vec!["aa".to_string(), "bb".to_string()]);
    }

    #[test]
    fn blank_lines_separate_top_level_blocks() {
        let out = render("a\n\nb", 40, false);
        assert_eq!(out.lines, vec!["a".to_string(), String::new(), "b".to_string()]);
    }

    #[test]
    fn no_line_ever_exceeds_the_width() {
        let md = "head\n\nsome paragraph with a very long unbroken word aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa and more text here\n\n- item with long word bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n\n> quoted text cccccccccccccccccccccccccccc\n\n```rust\nlet d = 111111111111111111111111111111111111111111111111;\n```\n";
        for width in [10, 20, 40] {
            let out = render(md, width, true);
            for line in &out.lines {
                let plain = strip_ansi(line);
                assert!(
                    disp_width(&plain) <= width,
                    "line exceeds width {width}: {plain:?}"
                );
            }
        }
    }

    #[test]
    fn wrapping_is_word_aware_and_drops_edge_spaces() {
        let out = render("hello world", 5, false);
        assert_eq!(out.lines, vec!["hello".to_string(), "world".to_string()]);
    }

    // ---- plain fallback (GRILLING 7.4) ----

    #[test]
    fn plain_mode_has_no_ansi() {
        let md = "# H\n\n**b** `c` [t](u)\n\n- a\n  - b\n\n> q\n\n---\n\n```rust\nx\n```\n";
        let out = render(md, 40, false);
        for line in &out.lines {
            assert!(!line.contains('\x1b'), "plain mode emitted an escape: {line:?}");
        }
    }

    #[test]
    fn unstyled_text_has_no_escapes_even_when_styled() {
        // Text with no styling (no emphasis, not in a quote or heading) must
        // stay free of escape sequences even in styled mode — serialize must
        // not emit resets for unstyled segments. (Code blocks take a separate
        // plain path, so this covers the inline plain-text segment.)
        let styled = render("hello world", 40, true);
        let plain = render("hello world", 40, false);
        assert_eq!(styled.lines, plain.lines);
        assert!(
            !styled.lines[0].contains('\x1b'),
            "unstyled segment emitted an escape: {:?}",
            styled.lines[0]
        );
    }

    // ---- the streaming protocol (GRILLING 7.1) ----

    #[test]
    fn streaming_matches_one_shot_char_by_char() {
        let md = "# Head\n\npara **bold** `code` and a [link](http://x)\n\n- a\n- b\n  - nested\n\n```rust\nlet x = 1;\n```\n\n> quote\n\n---\n\nfinal paragraph\n";
        assert_stream_matches_one_shot(md, 40, true);
        assert_stream_matches_one_shot(md, 40, false);
    }

    #[test]
    fn streaming_handles_late_emphasis_completion() {
        // The literal `**` renders first, then collapses to bold when the
        // closing delimiter arrives: the tail must be redrawn, not appended.
        assert_stream_matches_one_shot("some **bold** rest of the line", 30, true);
        assert_stream_matches_one_shot("some **bold** rest of the line", 30, false);
    }

    #[test]
    fn streaming_handles_an_open_fence_growing() {
        assert_stream_matches_one_shot("intro\n\n```rust\nlet x = 1;\nlet y = 2;\n", 30, true);
    }

    #[test]
    fn streaming_handles_a_setext_promotion() {
        // "title\n" renders as a paragraph, then "===" promotes it to a
        // heading: a retroactive change inside the open block.
        assert_stream_matches_one_shot("title\n===\n\nbody text", 30, true);
    }

    #[test]
    fn streaming_emits_nothing_for_whitespace() {
        let mut stream = Stream::new(40, true);
        let mut buf = String::new();
        stream.feed("", &mut buf);
        stream.feed("   ", &mut buf);
        stream.feed("\n  \n", &mut buf);
        assert!(buf.is_empty(), "whitespace-only deltas must emit nothing");
    }

    #[test]
    fn streaming_leaves_no_stale_rows_when_the_tail_shrinks() {
        // Emphasis completion shortens the rendered tail; the rows below the
        // new tail must be erased, not left stale.
        let screen = stream_screen("**bold**", 30, true);
        assert_eq!(screen, vec!["bold".to_string()]);
    }

    #[test]
    fn streaming_a_growing_list_is_stable() {
        assert_stream_matches_one_shot("- one\n- two\n- three\n", 30, false);
    }
}
