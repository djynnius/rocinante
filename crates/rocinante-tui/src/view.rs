//! Pure rendering of the [`App`] model onto a ratatui frame.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph};

use rocinante_core::config::Mode;

use rocinante_core::agent::events::{Addr, MemberStatus};

use crate::app::{
    App, Cell, FileCompleter, MARGIN_X, MARGIN_Y, MAX_INPUT_ROWS, ModelPicker, PermissionPrompt,
    QUIT_WINDOW, QuestionCard, RamSlider, RightPane, SIDEBAR_GAP, SIDEBAR_WIDTH, STATUS_HEIGHT,
    Selection, TranscriptView, VoiceState, VoiceView, member_status_text, transcript_lines,
    wrap_text,
};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Popup panel fill — lighter than the terminal background so modals read
/// as a raised layer, not just a border.
const POPUP_BG: Color = Color::Rgb(0x33, 0x33, 0x33);

/// Minimum frame width for the full block wordmark; narrower terminals get
/// the one-line fallback.
const WORDMARK_MIN_FRAME: u16 = 74;

/// Landing-screen tips, picked deterministically per session.
const TIPS: [&str; 5] = [
    "run /init to teach rocinante this project",
    "BRAINBOX.md remembers — /quit saves your session memory",
    "delegate: define [agents.*] and the task tool appears",
    "automate: /loop 5m <task> repeats it in the background — /loop lists, /loop stop 1 ends one",
    "/config <request> — the agent edits your config (model aliases, providers…)",
];

pub fn view(app: &App, frame: &mut Frame) {
    if !app.interacted {
        draw_landing(app, frame);
        return;
    }
    // Outer margin so nothing hugs the terminal edge.
    let inner = padded(frame.area());
    let (main_area, sidebar_area) = if app.pane_visible() {
        // A blank gap column separates the two panes — no divider line.
        let [main, _gap, side] = Layout::horizontal([
            Constraint::Min(1),
            Constraint::Length(SIDEBAR_GAP),
            Constraint::Length(app.pane_width()),
        ])
        .areas(inner);
        (main, Some(side))
    } else {
        (inner, None)
    };
    let turbo = app.mode == Mode::Turbo;
    let [transcript_area, input_area, turbo_area, status_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(app.input_box_height(main_area.width)),
        Constraint::Length(u16::from(turbo)),
        Constraint::Length(STATUS_HEIGHT),
    ])
    .areas(main_area);

    draw_transcript(app, frame, transcript_area);
    draw_input(app, frame, input_area);
    if turbo {
        draw_turbo_warning(frame, turbo_area);
    }
    // The status line stays slim only when the status pane carries the
    // model/mode/tokens.
    let status_pane = sidebar_area.is_some() && app.right_pane == RightPane::Status;
    draw_status(app, frame, status_area, status_pane);
    if let Some(side) = sidebar_area {
        match app.right_pane {
            RightPane::Status => draw_sidebar(app, frame, side),
            RightPane::Collaborate => {
                let body = draw_pane_hint(frame, side, "Esc or /collaborate off to close");
                draw_pane_lines(app, frame, body, collaborate_lines(app, side.width))
            }
            RightPane::Context => {
                let body = draw_pane_hint(frame, side, "Esc or /pane status to close");
                draw_pane_lines(
                    app,
                    frame,
                    body,
                    context_lines(app, side.width.saturating_sub(2) as usize),
                )
            }
        }
    }
    if app.context_open {
        draw_context_dashboard(app, frame);
    }
    if let Some(picker) = &app.model_picker {
        draw_model_picker(picker, frame);
    }
    if let Some(slider) = &app.ram_slider {
        draw_ram_slider(slider, frame);
    }
    if let Some(completer) = &app.file_completer {
        draw_file_completer(completer, frame);
    }
    if let Some(card) = app.question_cards.front() {
        draw_question_card(card, frame);
    }
    if let Some(prompt) = app.permissions.front() {
        draw_permission_modal(prompt, app.permission_scroll, frame);
    }
}

/// The lines of a question card's body: the question, its options (the
/// recommended one tagged, with who recommended it), the user's own
/// answer, and the keys.
fn question_card_lines(card: &QuestionCard, width: usize) -> Vec<Line<'static>> {
    let q = card.current();
    let mut lines: Vec<Line> = wrap_text(&q.question, width)
        .into_iter()
        .map(|l| Line::styled(l, Style::new().add_modifier(Modifier::BOLD)))
        .collect();
    lines.push(Line::from(""));
    let pick = Style::new().fg(BRAND_MAGENTA).add_modifier(Modifier::BOLD);
    let dim = Style::new().fg(Color::DarkGray);
    let green = Style::new().fg(Color::Green).add_modifier(Modifier::BOLD);
    let indent = "     ";
    let row = |n: usize, selected: bool| {
        let marker = if selected { "› " } else { "  " };
        Span::styled(
            format!("{marker}{n}. "),
            if selected { pick } else { Style::new() },
        )
    };
    let text_width = width.saturating_sub(indent.len()).max(8);
    for (i, option) in q.options.iter().enumerate() {
        let selected = card.selected == i;
        let style = if selected { pick } else { Style::new() };
        let tag = (i == 0 && q.recommended).then_some("  Recommended");
        let wrapped = wrap_text(option, text_width.saturating_sub(tag.map_or(0, str::len)));
        for (j, part) in wrapped.into_iter().enumerate() {
            let mut spans = if j == 0 {
                vec![row(i + 1, selected)]
            } else {
                vec![Span::raw(indent)]
            };
            spans.push(Span::styled(part, style));
            if j == 0
                && let Some(tag) = tag
            {
                spans.push(Span::styled(tag, green));
            }
            lines.push(Line::from(spans));
        }
        if i == 0
            && q.recommended
            && let Some(note) = &q.note
        {
            for part in wrap_text(note, text_width) {
                lines.push(Line::from(vec![Span::raw(indent), Span::styled(part, dim)]));
            }
        }
    }
    let own = card.own_row();
    let selected = card.selected == own;
    let mut spans = vec![row(own + 1, selected)];
    if card.draft.is_empty() {
        spans.push(Span::styled(
            "Write your own answer…",
            if selected { pick } else { dim },
        ));
        if selected {
            spans.push(Span::styled("▌", pick));
        }
        lines.push(Line::from(spans));
    } else {
        // The end of a long answer stays in view.
        let shown: String = {
            let chars: Vec<char> = card.draft.chars().collect();
            let room = text_width.saturating_sub(1);
            let start = chars.len().saturating_sub(room);
            let mut t: String = chars[start..].iter().collect();
            if start > 0 {
                t.replace_range(..t.chars().next().map_or(0, char::len_utf8), "…");
            }
            t
        };
        spans.push(Span::styled(shown, Style::new().fg(Color::White)));
        if selected {
            spans.push(Span::styled("▌", pick));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));
    let mut keys = String::from("↑↓ choose · Enter answer");
    if !q.options.is_empty() {
        keys.push_str(&format!(" · 1–{own} pick"));
    }
    keys.push_str(" · type your own · Esc skip");
    if card.at > 0 {
        keys.push_str(" · ← back");
    }
    for part in wrap_text(&keys, width) {
        lines.push(Line::styled(part, dim));
    }
    lines
}

fn draw_question_card(card: &QuestionCard, frame: &mut Frame) {
    let area = frame.area();
    let width = area.width.saturating_sub(6).clamp(24, 84);
    let lines = question_card_lines(card, width.saturating_sub(4) as usize);
    let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let rect = centered(area, width, height);
    let total = card.questions.len();
    let title = if total == 1 {
        " question ".to_string()
    } else {
        format!(" question {} of {total} ", card.at + 1)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(BRAND_MAGENTA))
        .padding(Padding::horizontal(1))
        .title(title);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::new().bg(POPUP_BG)),
        rect,
    );
}

/// Inset a rect by the chat-view outer margin.
fn padded(area: Rect) -> Rect {
    Rect {
        x: area.x + MARGIN_X,
        y: area.y + MARGIN_Y,
        width: area.width.saturating_sub(2 * MARGIN_X),
        height: area.height.saturating_sub(2 * MARGIN_Y),
    }
}

fn draw_transcript(app: &App, frame: &mut Frame, area: Rect) {
    let lines = transcript_lines(&app.cells, area.width as usize);
    let height = area.height as usize;
    let scroll = app.scroll.min(lines.len().saturating_sub(height));
    let end = lines.len() - scroll;
    let start = end.saturating_sub(height);
    let visible: Vec<Line> = lines[start..end].to_vec();
    app.transcript_view.set(TranscriptView {
        area,
        first: start,
        shown: end - start,
        width: area.width as usize,
    });
    let widths: Vec<usize> = visible.iter().map(Line::width).collect();
    frame.render_widget(Paragraph::new(visible), area);
    if let Some(sel) = app.selection.filter(|s| !s.is_empty()) {
        highlight_selection(frame, area, start, &widths, sel);
    }
}

/// Selected text: a blue background under it (the text keeps its colors).
const SELECTION_BG: Color = Color::Rgb(0x26, 0x4F, 0x78);

/// Paint the selection over the drawn transcript: from the anchor to the
/// head, each line up to its text's end.
fn highlight_selection(
    frame: &mut Frame,
    area: Rect,
    first: usize,
    widths: &[usize],
    sel: Selection,
) {
    let ((l0, c0), (l1, c1)) = sel.ordered();
    let buf = frame.buffer_mut();
    for (i, &w) in widths.iter().enumerate() {
        let line = first + i;
        if line < l0 || line > l1 {
            continue;
        }
        let from = if line == l0 { c0 } else { 0 };
        let to = if line == l1 { c1.min(w) } else { w };
        for x in from..to.min(area.width as usize) {
            buf[(area.x + x as u16, area.y + i as u16)].set_bg(SELECTION_BG);
        }
    }
}

/// Input text with the `▌` cursor inserted, character-wrapped to `width`
/// columns. Past [`MAX_INPUT_ROWS`] the window scrolls vertically so the
/// cursor row stays visible.
fn input_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    app.input_width.set(width);
    let chars: Vec<char> = app.input.text().chars().collect();
    let (rows, cursor_row) = crate::app::input_layout(&chars, app.input.cursor(), width);
    let visible = MAX_INPUT_ROWS.min(rows.len());
    let end = (cursor_row + 1).max(visible).min(rows.len());
    rows[end - visible..end]
        .iter()
        .cloned()
        .map(Line::raw)
        .collect()
}

fn draw_input(app: &App, frame: &mut Frame, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(Color::DarkGray))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    let lines = input_lines(app, inner.width as usize);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn mode_badge(mode: Mode) -> (&'static str, Color) {
    match mode {
        Mode::Normal => (" NORMAL ", Color::Rgb(0x90, 0xFC, 0xF9)),
        Mode::Auto => (" AUTO ", Color::Rgb(0xFF, 0x59, 0x64)),
        Mode::Plan => (" PLAN ", Color::Rgb(0xCB, 0x04, 0xA5)),
        Mode::Turbo => (" TURBO ", TURBO_RED),
    }
}

/// Turbo's badge and warning: white on a deep red.
const TURBO_RED: Color = Color::Rgb(0xC0, 0x00, 0x1A);

/// The row under the input box for as long as turbo is on: white, bold, on
/// red, the whole width (no italics: tmux shows them reversed).
fn turbo_warning_line(width: u16) -> Line<'static> {
    use rocinante_core::config::{
        TURBO_WARNING, TURBO_WARNING_MEDIUM, TURBO_WARNING_SHORT, TURBO_WARNING_TINY,
    };
    let width = width as usize;
    let full = format!("{TURBO_WARNING} /turbo or Shift+Tab leaves it.");
    let text = [full.as_str(), TURBO_WARNING_SHORT, TURBO_WARNING_MEDIUM]
        .into_iter()
        .find(|t| t.chars().count() + 2 <= width)
        .unwrap_or(TURBO_WARNING_TINY)
        .to_string();
    let mut shown: String = text.chars().take(width.saturating_sub(2)).collect();
    if shown.chars().count() < text.chars().count() {
        shown.pop();
        shown.push('…');
    }
    let pad = width.saturating_sub(shown.chars().count() + 1);
    Line::styled(
        format!(" {shown}{}", " ".repeat(pad)),
        Style::new()
            .fg(Color::White)
            .bg(TURBO_RED)
            .add_modifier(Modifier::BOLD),
    )
}

fn draw_turbo_warning(frame: &mut Frame, area: Rect) {
    frame.render_widget(Paragraph::new(turbo_warning_line(area.width)), area);
}

/// Legible badge text for a background: black on light colors, white on dark
/// (perceived-luminance threshold at the midpoint).
fn badge_fg(bg: Color) -> Color {
    match bg {
        Color::Rgb(r, g, b) => {
            let lum = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
            if lum > 128.0 {
                Color::Black
            } else {
                Color::White
            }
        }
        _ => Color::Black,
    }
}

/// Slim when the sidebar carries model/mode/tokens; full fallback otherwise.
fn draw_status(app: &App, frame: &mut Frame, area: Rect, sidebar: bool) {
    let mut spans = Vec::new();
    if !sidebar {
        let (label, color) = mode_badge(app.mode);
        spans.push(Span::styled(
            format!(" {} ", app.model_name),
            Style::new().add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            label,
            Style::new().fg(badge_fg(color)).bg(color),
        ));
        spans.push(Span::raw(format!(
            "  ↑{} ↓{} tok",
            fmt_tokens(app.prompt_tokens),
            fmt_tokens(app.completion_tokens)
        )));
        if !app.loops.is_empty() {
            let s = if app.loops.len() == 1 { "" } else { "s" };
            spans.push(Span::styled(
                format!("  ⟳ {} loop{s}", app.loops.len()),
                Style::new().fg(Color::DarkGray),
            ));
        }
        spans.push(Span::styled(
            format!("  ∴ {}", app.effort),
            Style::new().fg(Color::Magenta),
        ));
    }
    // Critical thinking (/thinking) is always visible: it changes how long
    // answers take.
    if app.scrutiny.thinking() {
        spans.push(Span::styled(
            "  ⚖ thinking",
            Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD),
        ));
    } else {
        spans.push(Span::styled(
            "  ⚖ thinking off",
            Style::new().fg(Color::DarkGray),
        ));
    }
    if let Some(voice) = &app.voice {
        spans.push(voice_span(voice));
    }
    if app.running {
        spans.push(Span::styled(
            format!(
                "  {} working · Esc cancels",
                SPINNER[app.spinner % SPINNER.len()]
            ),
            Style::new().fg(Color::Cyan),
        ));
    }
    match app.prompt_progress {
        Some((_, 0)) => spans.push(Span::styled(
            "  ⧗ loading model",
            Style::new().fg(Color::Yellow),
        )),
        Some((done, total)) => spans.push(Span::styled(
            format!("  ⧗ reading prompt {done}/{total}"),
            Style::new().fg(Color::Yellow),
        )),
        None => {}
    }
    if app.waiting_slot {
        spans.push(Span::styled(
            "  ⏳ waiting for a model slot",
            Style::new().fg(Color::Yellow),
        ));
    }
    if app.reviewing {
        spans.push(Span::styled(
            "  ⚖ reviewing",
            Style::new().fg(Color::Magenta),
        ));
    }
    if app.last_ctrl_c.is_some_and(|t| t.elapsed() < QUIT_WINDOW) {
        spans.push(Span::styled(
            "  ctrl+c again to quit",
            Style::new().fg(Color::Yellow),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// `/talk`'s status: what the microphone side is doing right now.
fn voice_span(voice: &VoiceView) -> Span<'static> {
    let who = voice
        .name
        .as_deref()
        .map(|n| format!(" {n}"))
        .unwrap_or_default();
    if voice.speaking {
        let how = match &voice.wake {
            Some(w) => format!("say “{}” or Esc stops", w.word()),
            None => "Esc stops".into(),
        };
        return Span::styled(
            format!("  🔊 replying aloud · {how}"),
            Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD),
        );
    }
    if let Some(learning) = &voice.learning
        && matches!(voice.state, VoiceState::Listening)
    {
        return Span::styled(
            format!(
                "  🎙 say “{}” ({}/{})",
                learning.word,
                learning.heard.len() + 1,
                crate::app::WAKE_TAKES
            ),
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        );
    }
    if let Some(w) = voice.wake.as_ref().filter(|_| voice.asleep())
        && matches!(voice.state, VoiceState::Listening)
    {
        return Span::styled(
            format!("  🎙{who} say “{}”", w.word()),
            Style::new().fg(Color::DarkGray),
        );
    }
    match &voice.state {
        VoiceState::Starting(what) => {
            Span::styled(format!("  🎙{who} {what}…"), Style::new().fg(Color::Yellow))
        }
        VoiceState::Listening => {
            Span::styled(format!("  🎙{who} listening"), Style::new().fg(Color::Green))
        }
        VoiceState::Hearing => Span::styled(
            format!("  ●{who} speaking"),
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        VoiceState::Transcribing => Span::styled(
            "  🎙 transcribing…".to_string(),
            Style::new().fg(Color::Yellow),
        ),
    }
}

// ---------------------------------------------------------------- wordmark

/// 5-row half-block glyphs, 6 columns each. `ROCINANTE` with 2-space gaps
/// assembles to 70 columns.
fn glyph(c: char) -> [&'static str; 5] {
    match c {
        'R' => [
            "█████▄", //
            "██  ██", //
            "█████▀", //
            "██ ▀█▄", //
            "██  ██", //
        ],
        'O' => [
            "▄████▄", //
            "██  ██", //
            "██  ██", //
            "██  ██", //
            "▀████▀", //
        ],
        'C' => [
            "▄████▄", //
            "██  ▀▀", //
            "██    ", //
            "██  ▄▄", //
            "▀████▀", //
        ],
        'I' => [
            "██████", //
            "  ██  ", //
            "  ██  ", //
            "  ██  ", //
            "██████", //
        ],
        'N' => [
            "██▄ ██", //
            "███▄██", //
            "██▀███", //
            "██ ▀██", //
            "██  ██", //
        ],
        'A' => [
            "▄████▄", //
            "██  ██", //
            "██████", //
            "██  ██", //
            "██  ██", //
        ],
        'T' => [
            "██████", //
            "  ██  ", //
            "  ██  ", //
            "  ██  ", //
            "  ██  ", //
        ],
        'E' => [
            "██████", //
            "██    ", //
            "█████ ", //
            "██    ", //
            "██████", //
        ],
        _ => ["      "; 5],
    }
}

/// The two-tone wordmark: per row, the dark `ROCI` half (with the gap that
/// separates it from `NANTE`) and the bright `NANTE` half.
fn wordmark_rows() -> [(String, String); 5] {
    let assemble = |letters: &str, row: usize| {
        letters
            .chars()
            .map(|c| glyph(c)[row])
            .collect::<Vec<_>>()
            .join("  ")
    };
    std::array::from_fn(|row| {
        (
            format!("{}  ", assemble("ROCI", row)),
            assemble("NANTE", row),
        )
    })
}

/// Deterministic tip pick — no rand dependency, stable within a session.
fn pick_tip(model_name: &str) -> &'static str {
    TIPS[model_name.chars().count() % TIPS.len()]
}

// ----------------------------------------------------------------- landing

/// OpenCode-style landing: centered wordmark, one prominent input box with
/// the mode+model line inside, right-aligned hints, a tip, and a footer.
fn draw_landing(app: &App, frame: &mut Frame) {
    let area = frame.area();
    let dim = Style::new().fg(Color::DarkGray);
    let notices: Vec<&str> = app
        .cells
        .iter()
        .filter_map(|c| match c {
            Cell::Notice(n) => Some(n.as_str()),
            _ => None,
        })
        .collect();

    let wm_h: u16 = if area.width >= WORDMARK_MIN_FRAME {
        5
    } else {
        1
    };
    let notices_h = if notices.is_empty() {
        0
    } else {
        notices.len() as u16 + 1
    };
    // Input box: ~60% width; grows as wrapped input needs more rows, with a
    // mode+model line inside beneath the text.
    let box_w = (area.width * 3 / 5)
        .clamp(44, 84)
        .min(area.width.saturating_sub(2));
    let box_h = app.input_box_height(box_w) + 1; // + mode/model line
    // wordmark · gap · box · hints · gap · tip · notices
    let total = wm_h + 1 + box_h + 1 + 1 + 1 + notices_h;
    let mut y = area.y + area.height.saturating_sub(total) / 2;
    let rect = |height: u16, y: &mut u16| {
        let r = Rect {
            x: area.x,
            y: *y,
            width: area.width,
            height,
        }
        .intersection(area);
        *y += height;
        r
    };

    // Wordmark: ROCI dark, NANTE bright.
    let wm_rect = rect(wm_h, &mut y);
    let wm: Vec<Line> = if wm_h == 5 {
        wordmark_rows()
            .into_iter()
            .map(|(roci, nante)| {
                Line::from(vec![
                    Span::styled(roci, Style::new().fg(Color::Rgb(0xF4, 0x33, 0xAB))),
                    Span::styled(nante, Style::new().fg(Color::Rgb(0x00, 0xB4, 0xD8))),
                ])
            })
            .collect()
    } else {
        vec![Line::styled(
            "▄▀ rocinante",
            Style::new().add_modifier(Modifier::BOLD),
        )]
    };
    frame.render_widget(Paragraph::new(wm).centered(), wm_rect);
    y += 1; // gap

    let box_rect = Rect {
        x: area.x + (area.width - box_w) / 2,
        y,
        width: box_w,
        height: box_h,
    }
    .intersection(area);
    y += box_h;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dim)
        .padding(Padding::horizontal(1));
    let inner = block.inner(box_rect);
    let mut lines = if app.input.is_empty() {
        vec![Line::styled(
            "▌ Ask anything… \"fix a TODO in the codebase\"",
            dim,
        )]
    } else {
        input_lines(app, inner.width as usize)
    };
    let (label, color) = mode_badge(app.mode);
    let mut second = vec![
        Span::styled(label, Style::new().fg(badge_fg(color)).bg(color)),
        Span::styled(format!(" · {}", app.model_name), dim),
    ];
    second.push(Span::styled(
        format!(" ∴ {}", app.effort),
        Style::new().fg(Color::Magenta),
    ));
    lines.push(Line::from(second));
    frame.render_widget(Paragraph::new(lines).block(block), box_rect);

    // Hints, right-aligned to the box edge.
    let key = Style::new().fg(Color::Gray).add_modifier(Modifier::BOLD);
    let hints = Line::from(vec![
        Span::styled("shift+tab", key),
        Span::styled(" mode  ", dim),
        Span::styled("/model", key),
        Span::styled(" models  ", dim),
        Span::styled("/effort", key),
        Span::styled(" reasoning  ", dim),
        Span::styled("/loop", key),
        Span::styled(" repeat", dim),
    ]);
    let hints_rect = Rect {
        x: box_rect.x,
        y,
        width: box_rect.width,
        height: 1,
    }
    .intersection(area);
    y += 2; // hints + gap
    // In turbo the warning takes the hints' place, right under the box.
    if app.mode == Mode::Turbo {
        frame.render_widget(
            Paragraph::new(turbo_warning_line(hints_rect.width)),
            hints_rect,
        );
    } else {
        frame.render_widget(Paragraph::new(hints).right_aligned(), hints_rect);
    }

    // Tip.
    let tip = Line::from(vec![
        Span::styled("● ", Style::new().fg(Color::Indexed(208))),
        Span::styled("Tip  ", Style::new().add_modifier(Modifier::BOLD)),
        Span::styled(pick_tip(&app.model_name), dim),
    ]);
    let tip_rect = rect(1, &mut y);
    frame.render_widget(Paragraph::new(tip).centered(), tip_rect);

    // Resume notices, dim, under the tip.
    if !notices.is_empty() {
        y += 1;
        let lines: Vec<Line> = notices
            .iter()
            .map(|n| Line::styled((*n).to_string(), dim))
            .collect();
        let r = rect(notices.len() as u16, &mut y);
        frame.render_widget(Paragraph::new(lines).centered(), r);
    }

    // Footer: `~` bottom-left, version bottom-right.
    let footer = Rect {
        x: area.x,
        y: area.y + area.height.saturating_sub(1),
        width: area.width,
        height: 1,
    }
    .intersection(area);
    frame.render_widget(Paragraph::new(Span::styled(" ~", dim)), footer);
    if !app.session.version.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(format!("v{} ", app.session.version), dim)).right_aligned(),
            footer,
        );
    }
}

// ----------------------------------------------------------------- sidebar

/// 10-segment context gauge, e.g. `▰▰▱▱▱▱▱▱▱▱ 18%`; overfull clamps to 100%.
fn ctx_gauge(used: u64, num_ctx: u32) -> String {
    let pct = if num_ctx == 0 {
        0
    } else {
        (used * 100 / num_ctx as u64).min(100)
    };
    let filled = ((pct + 5) / 10) as usize;
    format!("{}{} {pct}%", "▰".repeat(filled), "▱".repeat(10 - filled))
}

/// Crush-style live sidebar content; pure so tests can assert the sections.
/// Brand colors, shared with the landing wordmark.
const BRAND_MAGENTA: Color = Color::Rgb(0xF4, 0x33, 0xAB);
const BRAND_CYAN: Color = Color::Rgb(0x00, 0xB4, 0xD8);

fn sidebar_lines(app: &App) -> Vec<Line<'static>> {
    const SKILL_CAP: usize = 8;
    const LOOP_CAP: usize = 5;
    let dim = Style::new().fg(Color::DarkGray);
    let body_w = SIDEBAR_WIDTH as usize - 2; // left padding only, no border
    let mut out = Vec::new();

    // Brand logo: ROCI magenta + NANTE cyan, bold and letter-spaced so the
    // wordmark reads larger than the body text. Beneath it a single cyan
    // triple-bar rule (≡) — three lines packed tight into one row's height,
    // like the diagonal strokes in Crush rather than three full rows apart.
    let bold = Modifier::BOLD;
    let roci = "R O C I";
    let nante = "N A N T E";
    out.push(Line::from(vec![
        Span::styled(roci, Style::new().fg(BRAND_MAGENTA).add_modifier(bold)),
        Span::styled(
            format!(" {nante}"),
            Style::new().fg(BRAND_CYAN).add_modifier(bold),
        ),
    ]));
    let rule_w = roci.chars().count() + 1 + nante.chars().count();
    out.push(Line::from(Span::styled(
        "≡".repeat(rule_w),
        Style::new().fg(BRAND_CYAN),
    )));
    if !app.session.version.is_empty() {
        out.push(Line::styled(format!("v{}", app.session.version), dim));
    }
    out.push(Line::default());

    out.push(Line::styled("MODEL", dim));
    for part in wrap_text(&app.model_name, body_w) {
        out.push(Line::raw(part));
    }
    let (label, color) = mode_badge(app.mode);
    let mut mode_line = vec![Span::styled(
        label,
        Style::new().fg(badge_fg(color)).bg(color),
    )];
    mode_line.push(Span::styled(
        format!(" ∴ {}", app.effort),
        Style::new().fg(Color::Magenta),
    ));
    out.push(Line::from(mode_line));
    out.push(Line::default());

    out.push(Line::styled("TOKENS", dim));
    out.push(Line::raw(format!(
        "↑ {} prompt",
        fmt_tokens(app.prompt_tokens)
    )));
    out.push(Line::raw(format!(
        "↓ {} completion",
        fmt_tokens(app.completion_tokens)
    )));
    if app.session.num_ctx > 0 {
        out.push(Line::from(vec![
            Span::styled("ctx ", dim),
            Span::raw(ctx_gauge(app.last_prompt_tokens, app.session.num_ctx)),
        ]));
    }

    // User agents are always listed; built-ins surface only while running
    // (spinner) or after acting this turn (✓) — never as idle rows.
    let builtins_in_use = app
        .session
        .builtin_agents
        .iter()
        .filter(|name| app.running_count(name) > 0 || app.active_agents.contains(*name));
    let listed: Vec<&String> = app.session.agents.iter().chain(builtins_in_use).collect();
    if !listed.is_empty() {
        out.push(Line::default());
        out.push(Line::styled("AGENTS", dim));
        for name in listed {
            let running = app.running_count(name);
            if running > 0 {
                // Running right now: animated spinner + instance count.
                let glyph = SPINNER[app.spinner % SPINNER.len()];
                let mut spans = vec![
                    Span::styled(format!("{glyph} "), Style::new().fg(Color::Cyan)),
                    Span::styled(
                        name.clone(),
                        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                    ),
                ];
                if running > 1 {
                    spans.push(Span::styled(
                        format!(" ×{running}"),
                        Style::new().fg(Color::Cyan),
                    ));
                }
                out.push(Line::from(spans));
            } else if app.active_agents.contains(name) {
                // Ran this turn, now idle.
                out.push(Line::from(vec![
                    Span::styled("✓ ", Style::new().fg(Color::Green)),
                    Span::styled(name.clone(), Style::new().fg(Color::Green)),
                ]));
            } else {
                out.push(Line::from(vec![
                    Span::styled("○ ", dim),
                    Span::styled(name.clone(), dim),
                ]));
            }
        }
    }

    if !app.session.skills.is_empty() {
        out.push(Line::default());
        out.push(Line::styled("SKILLS", dim));
        for name in app.session.skills.iter().take(SKILL_CAP) {
            out.push(Line::styled(name.clone(), dim));
        }
        if app.session.skills.len() > SKILL_CAP {
            out.push(Line::styled(
                format!("+{} more", app.session.skills.len() - SKILL_CAP),
                dim,
            ));
        }
    }

    let mut session_rows: Vec<Line<'static>> = Vec::new();
    // Each loop by its number, as `/loop stop 2` wants it.
    for l in app.loops.iter().take(LOOP_CAP) {
        let glyph = if l.running {
            SPINNER[app.spinner % SPINNER.len()]
        } else {
            "⟳"
        };
        let mut row = format!("{glyph} {} {} · {}", l.id, l.when, l.task);
        let room = SIDEBAR_WIDTH as usize - 2;
        if row.chars().count() > room {
            row = row.chars().take(room - 1).collect::<String>() + "…";
        }
        session_rows.push(Line::styled(row, Style::new().fg(Color::Cyan)));
    }
    if app.loops.len() > LOOP_CAP {
        session_rows.push(Line::styled(
            format!("+{} more — /loop lists them", app.loops.len() - LOOP_CAP),
            dim,
        ));
    }
    if let Some(pin) = &app.submodel {
        session_rows.push(Line::styled(
            format!("⚲ subagents: {pin}"),
            Style::new().fg(Color::Cyan),
        ));
    }
    if app.session.mcp_tools > 0 {
        session_rows.push(Line::raw(format!("mcp tools: {}", app.session.mcp_tools)));
    }
    if app.session.lsp_available {
        session_rows.push(Line::raw("lsp ready"));
    }
    if let Some((lane, used, budget)) = &app.slots {
        session_rows.push(Line::raw(format!(
            "slots {}/{budget} {lane}",
            budget.saturating_sub(*used)
        )));
    }
    if let Some(critic) = app
        .scrutiny
        .critic
        .as_ref()
        .filter(|c| **c != app.model_name)
    {
        session_rows.push(Line::styled(
            format!("⚖ critic: {critic}"),
            Style::new().fg(Color::Magenta),
        ));
    }
    if !session_rows.is_empty() {
        out.push(Line::default());
        out.push(Line::styled("SESSION", dim));
        out.append(&mut session_rows);
    }
    out
}

/// Pin a dim one-line `hint` (how to get back to the status pane) to the
/// bottom of `area`, out of the scrolled content; returns the rows above it.
fn draw_pane_hint(frame: &mut Frame, area: Rect, hint: &str) -> Rect {
    if area.height < 4 {
        return area;
    }
    let [body, footer] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
    let line = Line::styled(hint.to_string(), Style::new().fg(Color::DarkGray));
    let block = Block::default().padding(Padding::left(1));
    frame.render_widget(Paragraph::new(line).block(block), footer);
    body
}

/// Render pane `lines` in `area`, scrolled by `pane_scroll`: the crew feed
/// is anchored at the bottom (newest last, Shift+PgUp goes back), the
/// context breakdown at the top (Shift+PgDn goes down).
fn draw_pane_lines(app: &App, frame: &mut Frame, area: Rect, lines: Vec<Line<'static>>) {
    let height = area.height as usize;
    let max = lines.len().saturating_sub(height);
    let start = if app.right_pane == RightPane::Context {
        app.pane_scroll.min(max)
    } else {
        max.saturating_sub(app.pane_scroll.min(max))
    };
    let visible: Vec<Line> = lines.into_iter().skip(start).take(height).collect();
    let block = Block::default().padding(Padding::left(1));
    frame.render_widget(Paragraph::new(visible).block(block), area);
}

fn member_glyph(app: &App, status: &MemberStatus, dropped: bool) -> (String, Style) {
    if dropped {
        return ("✕".into(), Style::new().fg(Color::DarkGray));
    }
    match status {
        MemberStatus::Idle => ("○".into(), Style::new().fg(Color::DarkGray)),
        MemberStatus::Working { .. } => (
            SPINNER[app.spinner % SPINNER.len()].into(),
            Style::new().fg(Color::Cyan),
        ),
        MemberStatus::WaitingPermission => ("?".into(), Style::new().fg(Color::Yellow)),
        MemberStatus::Queued(_) => ("…".into(), Style::new().fg(Color::Cyan)),
        MemberStatus::WaitingSlot | MemberStatus::WaitingWrite { .. } => {
            ("⏳".into(), Style::new().fg(Color::Yellow))
        }
    }
}

fn mmss(secs: u64) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

/// The collaborate pane: crew roster on top, the message feed below.
fn collaborate_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let dim = Style::new().fg(Color::DarkGray);
    let head = Style::new().fg(BRAND_MAGENTA).add_modifier(Modifier::BOLD);
    let w = width.saturating_sub(2) as usize;
    let mut out: Vec<Line<'static>> = vec![Line::styled("CREW", head)];
    if app.roster.is_empty() {
        let members = if app.session.crew.is_empty() {
            "crew off".to_string()
        } else {
            app.session.crew.join(", ")
        };
        out.extend(
            wrap_text(
                &format!("no one aboard yet — message a member with @name ({members})"),
                w,
            )
            .into_iter()
            .map(|l| Line::styled(l, dim)),
        );
    }
    for (name, entry) in &app.roster {
        let (glyph, style) = member_glyph(app, &entry.status, entry.dropped.is_some());
        let elapsed = match &entry.status {
            MemberStatus::Working { since, .. } => format!(" {}", mmss(since.elapsed().as_secs())),
            _ => String::new(),
        };
        let mut state = member_status_text(entry);
        if entry.queued > 0 && !matches!(entry.status, MemberStatus::Queued(_)) {
            state.push_str(&format!(" +{} queued", entry.queued));
        }
        let fixed = 2 + name.chars().count() + 1 + elapsed.chars().count();
        let room = w.saturating_sub(fixed).max(4);
        if state.chars().count() > room {
            state = state
                .chars()
                .take(room.saturating_sub(1))
                .collect::<String>()
                + "…";
        }
        let mut name_style = Style::new().add_modifier(Modifier::BOLD);
        if let Some(color) = app.crew_colors.get(name) {
            name_style = name_style.fg(*color);
        }
        out.push(Line::from(vec![
            Span::styled(format!("{glyph} "), style),
            Span::styled(name.clone(), name_style),
            Span::raw(" "),
            Span::styled(state, dim),
            Span::styled(elapsed, dim),
        ]));
    }
    let tokens: Vec<String> = app
        .roster
        .iter()
        .filter(|(_, e)| e.tokens > 0)
        .map(|(n, e)| format!("{n} {}", fmt_tokens(e.tokens)))
        .collect();
    if !tokens.is_empty() {
        out.extend(
            wrap_text(&format!("tokens: {}", tokens.join(" · ")), w)
                .into_iter()
                .map(|l| Line::styled(l, dim)),
        );
    }
    out.push(Line::default());
    out.push(Line::styled("FEED", head));
    if app.feed.is_empty() {
        out.push(Line::styled("@name <message> talks to a member", dim));
        out.push(Line::styled(
            "@name status · @name !stop · @name report",
            dim,
        ));
    }
    for entry in &app.feed {
        // Main↔member traffic is dim so the user's own thread stands out.
        let user_side = matches!(entry.from, Addr::User) || matches!(entry.to, Addr::User);
        let (prefix_style, body_style) = if user_side {
            (
                Style::new().fg(BRAND_CYAN).add_modifier(Modifier::BOLD),
                Style::new(),
            )
        } else {
            (dim, dim)
        };
        // Members wear their session colour; you and main keep the
        // header style.
        let addr = |a: &Addr| {
            let style = match a {
                Addr::Member(name) => match app.crew_colors.get(name) {
                    Some(color) if user_side => {
                        Style::new().fg(*color).add_modifier(Modifier::BOLD)
                    }
                    Some(color) => Style::new().fg(*color),
                    None => prefix_style,
                },
                _ => prefix_style,
            };
            Span::styled(a.to_string(), style)
        };
        out.push(Line::from(vec![
            addr(&entry.from),
            Span::styled(" → ", prefix_style),
            addr(&entry.to),
        ]));
        for line in wrap_text(entry.text.trim(), w.saturating_sub(2).max(8)) {
            out.push(Line::styled(format!("  {line}"), body_style));
        }
    }
    out
}

fn draw_sidebar(app: &App, frame: &mut Frame, area: Rect) {
    // Borderless: the gap column to its left provides separation. A small
    // left padding keeps text off the edge.
    let block = Block::default().padding(Padding::left(1));
    frame.render_widget(Paragraph::new(sidebar_lines(app)).block(block), area);
}

/// The `/model` overlay: scroll with Up/Down, Enter switches, Esc closes.
fn draw_model_picker(picker: &ModelPicker, frame: &mut Frame) {
    let area = frame.area();
    let longest = picker
        .entries
        .iter()
        .map(|e| e.label.chars().count())
        .max()
        .unwrap_or(0) as u16;
    let width = (longest + 16).clamp(36, area.width.saturating_sub(4));
    let max_rows = area.height.saturating_sub(6) as usize;
    let visible = picker.entries.len().min(max_rows.max(1));
    let rect = centered(area, width, visible as u16 + 3);

    // Window the list so the selection stays visible.
    let end = (picker.selected + 1).max(visible).min(picker.entries.len());
    let start = end - visible;
    let mut lines: Vec<Line> = Vec::new();
    for (i, entry) in picker.entries.iter().enumerate().take(end).skip(start) {
        let is_current = picker.current == Some(i);
        let label = if is_current {
            format!("{} (current)", entry.label)
        } else {
            entry.label.clone()
        };
        if i == picker.selected {
            lines.push(Line::from(vec![
                Span::styled("▌ ", Style::new().fg(BRAND_MAGENTA)),
                Span::styled(
                    label,
                    Style::new().fg(BRAND_MAGENTA).add_modifier(Modifier::BOLD),
                ),
            ]));
        } else {
            let style = if is_current {
                Style::new().fg(Color::Gray)
            } else {
                Style::new()
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(label, style),
            ]));
        }
    }
    let footer = if picker.entries.len() > visible {
        format!(
            "↑↓ select · enter switch · esc close · {}/{}",
            picker.selected + 1,
            picker.entries.len()
        )
    } else {
        "↑↓ select · enter switch · esc close".to_string()
    };
    lines.push(Line::styled(footer, Style::new().fg(Color::DarkGray)));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(BRAND_MAGENTA))
        .padding(Padding::horizontal(1))
        .title(picker.title.clone());
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::new().bg(POPUP_BG)),
        rect,
    );
}

/// The `/ram` overlay: the five profiles in a row, ←→ to choose, with
/// what the chosen one allows and, when a model is waiting, whether it
/// would fit.
fn draw_ram_slider(slider: &RamSlider, frame: &mut Frame) {
    let area = frame.area();
    let dim = Style::new().fg(Color::DarkGray);
    let mut row: Vec<Span> = vec![Span::raw(" ")];
    for (i, choice) in slider.profiles.iter().enumerate() {
        if i > 0 {
            row.push(Span::styled(" ── ", dim));
        }
        let name = choice.profile.name();
        if i == slider.selected {
            row.push(Span::styled(
                format!("[{name}]"),
                Style::new().fg(BRAND_MAGENTA).add_modifier(Modifier::BOLD),
            ));
        } else if i == slider.current {
            row.push(Span::styled(
                format!(" {name} "),
                Style::new().fg(Color::White),
            ));
        } else {
            row.push(Span::styled(
                format!(" {name} "),
                Style::new().fg(Color::Gray),
            ));
        }
    }
    let row_width: usize = row.iter().map(|s| s.content.chars().count()).sum();
    let width = (row_width as u16 + 6).clamp(44, area.width.saturating_sub(4).max(44));
    let inner = width.saturating_sub(4) as usize;

    let chosen = &slider.profiles[slider.selected];
    let mut lines = vec![Line::from(row), Line::raw("")];
    let mut head = format!("{} · up to {}", chosen.profile.name(), chosen.limit);
    if slider.selected == slider.current {
        head.push_str(" · in use");
    }
    lines.push(Line::styled(
        head,
        Style::new().add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::styled(
        chosen.profile.blurb().to_string(),
        Style::new().fg(Color::Gray),
    ));
    if let Some(pending) = &slider.pending {
        lines.push(Line::raw(""));
        for part in wrap_plain(&pending.why.replace('`', ""), inner) {
            lines.push(Line::raw(part));
        }
        let verdict = match chosen.fits {
            Some(true) => Span::styled(
                format!(
                    "✓ fits — Enter saves {} and switches",
                    chosen.profile.name()
                ),
                Style::new().fg(Color::Green),
            ),
            _ => Span::styled(
                "✗ still too big with this profile".to_string(),
                Style::new().fg(Color::Red),
            ),
        };
        lines.push(Line::from(verdict));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        format!("this machine: {}", slider.machine),
        dim,
    ));
    lines.push(Line::styled("←→ choose · enter save · esc cancel", dim));

    let rect = centered(area, width, lines.len() as u16 + 2);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(BRAND_MAGENTA))
        .padding(Padding::horizontal(1))
        .title(" /ram · memory profile ");
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::new().bg(POPUP_BG)),
        rect,
    );
}

/// Greedy word wrap of plain text to `width` columns.
fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let fits = line.chars().count() + 1 + word.chars().count() <= width.max(1);
        if !line.is_empty() && !fits {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// The `@`-file autocomplete overlay: a centered list of matching project
/// paths, cyan-bordered, navigated with ↑↓ and inserted with Tab/Enter.
fn draw_file_completer(completer: &FileCompleter, frame: &mut Frame) {
    const CYAN: Color = Color::Rgb(0x33, 0xC7, 0xDE);
    let area = frame.area();
    let longest = completer
        .matches
        .iter()
        .map(|e| e.chars().count())
        .max()
        .unwrap_or(0) as u16;
    let width = (longest + 6).clamp(30, area.width.saturating_sub(4));
    let max_rows = area.height.saturating_sub(6) as usize;
    let visible = completer.matches.len().min(max_rows.max(1));
    let rect = centered(area, width, visible as u16 + 3);

    // Window the list so the selection stays visible.
    let end = (completer.selected + 1)
        .max(visible)
        .min(completer.matches.len());
    let start = end - visible;
    let mut lines: Vec<Line> = Vec::new();
    for (i, entry) in completer.matches.iter().enumerate().take(end).skip(start) {
        if i == completer.selected {
            lines.push(Line::from(vec![
                Span::styled("▌ ", Style::new().fg(CYAN)),
                Span::styled(
                    entry.clone(),
                    Style::new().fg(CYAN).add_modifier(Modifier::BOLD),
                ),
            ]));
        } else {
            lines.push(Line::from(vec![Span::raw("  "), Span::raw(entry.clone())]));
        }
    }
    let footer = if completer.matches.len() > visible {
        format!(
            "↑↓ · Tab/Enter insert · Esc close · {}/{}",
            completer.selected + 1,
            completer.matches.len()
        )
    } else {
        "↑↓ · Tab/Enter insert · Esc close".to_string()
    };
    lines.push(Line::styled(footer, Style::new().fg(Color::DarkGray)));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(CYAN))
        .padding(Padding::horizontal(1))
        .title(" files ");
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::new().bg(POPUP_BG)),
        rect,
    );
}

/// The `/context` dashboard: a near-full-screen overlay breaking down what
/// fills the context window — system-prompt categories, per-skill standing
/// cost, agents, and the memory head. Scroll with ↑↓/PgUp/PgDn, Esc closes.
fn draw_context_dashboard(app: &App, frame: &mut Frame) {
    let area = frame.area();
    let width = area.width.saturating_sub(6).clamp(40, 96);
    let height = area.height.saturating_sub(2);
    let rect = centered(area, width, height);
    let inner = width.saturating_sub(4) as usize;
    let dim = Style::new().fg(Color::DarkGray);
    let lines = context_lines(app, inner);

    // Window to the visible height and scroll offset.
    let body_rows = height.saturating_sub(3) as usize;
    let max_scroll = lines.len().saturating_sub(body_rows);
    let offset = app.context_scroll.min(max_scroll);
    let mut shown: Vec<Line> = lines.into_iter().skip(offset).take(body_rows).collect();
    shown.push(Line::styled(
        format!("↑↓/PgUp/PgDn scroll · esc close   {}+", offset),
        dim,
    ));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(BRAND_MAGENTA))
        .padding(Padding::horizontal(1))
        .title(" context ");
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(shown)
            .block(block)
            .style(Style::new().bg(POPUP_BG)),
        rect,
    );
}

/// The `/context` breakdown, `inner` columns wide: the overlay and the
/// context pane render the same lines.
fn context_lines(app: &App, inner: usize) -> Vec<Line<'static>> {
    let b = &app.session.breakdown;
    let num_ctx = app.session.num_ctx as u64;
    let system_msg = (b.system_base
        + b.skills_preamble
        + b.delegation
        + b.pilot
        + b.instructions
        + b.lessons
        + b.brainbox) as u64;
    let static_total = system_msg + b.tools as u64;
    let measured = app.last_prompt_tokens > 0;
    let grand = if measured {
        app.last_prompt_tokens
    } else {
        static_total
    };
    let messages = app.last_prompt_tokens.saturating_sub(static_total);
    let free = num_ctx.saturating_sub(grand);

    let dim = Style::new().fg(Color::DarkGray);
    let head = Style::new().fg(BRAND_MAGENTA).add_modifier(Modifier::BOLD);
    // "label ......  1.2k   8%" padded to the inner width.
    let row = |label: &str, indent: usize, tokens: u64, num_ctx: u64| -> Line<'static> {
        let pct = tokens
            .checked_mul(100)
            .and_then(|t| t.checked_div(num_ctx))
            .unwrap_or(0);
        let right = format!("{:>7}  {:>3}%", fmt_tokens(tokens), pct);
        let lw = inner.saturating_sub(right.len() + indent);
        let mut label = label.chars().take(lw).collect::<String>();
        while label.chars().count() < lw {
            label.push(' ');
        }
        Line::from(vec![
            Span::raw(" ".repeat(indent)),
            Span::raw(label),
            Span::styled(right, dim),
        ])
    };

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("model  ", dim),
        Span::raw(app.model_name.clone()),
    ]));
    let label = if measured {
        "measured last request"
    } else {
        "estimated (no turn yet)"
    };
    lines.push(Line::from(vec![
        Span::raw(format!(
            "{} / {} tokens  ",
            fmt_tokens(grand),
            fmt_tokens(num_ctx)
        )),
        Span::styled(
            ctx_gauge(grand, app.session.num_ctx),
            Style::new().fg(BRAND_MAGENTA),
        ),
    ]));
    lines.push(Line::styled(format!("  ({label})"), dim));
    lines.push(Line::from(""));

    lines.push(Line::styled("CONTEXT USAGE", head));
    lines.push(row("System prompt", 0, system_msg, num_ctx));
    lines.push(row("· base rules", 2, b.system_base as u64, num_ctx));
    lines.push(row("· skills index", 2, b.skills_preamble as u64, num_ctx));
    lines.push(row(
        "· delegation briefing",
        2,
        b.delegation as u64,
        num_ctx,
    ));
    lines.push(row("· PILOT.md", 2, b.pilot as u64, num_ctx));
    let instructions = if b.instruction_names.is_empty() {
        "· AGENTS.md".to_string()
    } else {
        format!("· {}", b.instruction_names)
    };
    lines.push(row(&instructions, 2, b.instructions as u64, num_ctx));
    lines.push(row("· lessons (global)", 2, b.lessons as u64, num_ctx));
    lines.push(row(
        "· memory (BRAINBOX head)",
        2,
        b.brainbox as u64,
        num_ctx,
    ));
    lines.push(row("Tool schemas", 0, b.tools as u64, num_ctx));
    lines.push(row("Conversation messages", 0, messages, num_ctx));
    lines.push(row("Free space", 0, free, num_ctx));
    lines.push(Line::from(""));

    lines.push(Line::styled(
        format!(
            "SKILLS INDEX ({}) — standing cost of listing each",
            b.per_skill.len()
        ),
        head,
    ));
    for (name, tok) in &b.per_skill {
        lines.push(row(name, 2, *tok as u64, num_ctx));
    }
    lines.push(Line::from(""));

    let agents: Vec<String> = app
        .session
        .agents
        .iter()
        .chain(app.session.builtin_agents.iter())
        .cloned()
        .collect();
    lines.push(Line::styled(
        format!(
            "AGENTS ({}) — invoked via task, no standing context cost",
            agents.len()
        ),
        head,
    ));
    if agents.is_empty() {
        lines.push(Line::styled("  (none)", dim));
    } else {
        lines.push(Line::styled(
            format!("  {}", agents.join(", ")),
            Style::new(),
        ));
    }
    lines.push(Line::from(""));

    lines.push(Line::styled("MEMORY (BRAINBOX.md) — read on demand", head));
    match &b.memory_preview {
        Some(text) => {
            for l in text.lines().take(40) {
                lines.push(Line::styled(format!("  {l}"), Style::new().fg(Color::Gray)));
            }
        }
        None => lines.push(Line::styled("  (no BRAINBOX.md yet)", dim)),
    }
    lines.push(Line::from(""));

    lines.push(Line::styled(
        "GLOBAL RULES (~/.rocinante/LESSONS.md) — /remember to add",
        head,
    ));
    match &b.lessons_preview {
        Some(text) => {
            for l in text.lines().take(40) {
                lines.push(Line::styled(format!("  {l}"), Style::new().fg(Color::Gray)));
            }
        }
        None => lines.push(Line::styled("  (none yet)", dim)),
    }

    lines
}

/// Wrapped detail lines for the permission modal, one styled Line per
/// wrapped row; pure so tests can assert no truncation.
fn permission_detail_lines(detail: &str, body_width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for line in detail.lines() {
        let style = match line.as_bytes().first() {
            Some(b'+') => Style::new().fg(Color::Green),
            Some(b'-') => Style::new().fg(Color::Red),
            Some(b'@') => Style::new().fg(Color::Cyan),
            _ => Style::new().fg(Color::DarkGray),
        };
        let parts = wrap_text(line, body_width);
        if parts.is_empty() {
            out.push(Line::styled(String::new(), style));
        }
        for part in parts {
            out.push(Line::styled(part, style));
        }
    }
    out
}

fn draw_permission_modal(prompt: &PermissionPrompt, scroll: usize, frame: &mut Frame) {
    let area = frame.area();
    let has_detail = prompt.detail.is_some();
    let width = if has_detail {
        area.width.saturating_sub(6).clamp(24, 100)
    } else {
        area.width.saturating_sub(6).clamp(24, 72)
    };
    let body_width = width.saturating_sub(4) as usize;
    let summary = wrap_text(&prompt.summary, body_width);

    // Full wrapped detail — nothing truncated; overflow scrolls instead.
    let detail_lines: Vec<Line> = match &prompt.detail {
        Some(detail) => permission_detail_lines(detail, body_width),
        None => Vec::new(),
    };
    let total = detail_lines.len();
    // Rows the frame spends outside the detail body: borders, summary,
    // blank separators, footer.
    let chrome = 2 + summary.len() + usize::from(has_detail) + 2;
    let budget = (area.height.saturating_sub(2) as usize)
        .saturating_sub(chrome)
        .max(usize::from(has_detail) * 4);
    let shown_n = total.min(budget);
    let offset = scroll.min(total - shown_n);
    let shown: Vec<Line> = detail_lines
        .into_iter()
        .skip(offset)
        .take(shown_n)
        .collect();

    let height = ((chrome + shown_n) as u16).min(area.height.saturating_sub(2));
    let rect = centered(area, width, height);

    let mut lines: Vec<Line> = summary.into_iter().map(Line::from).collect();
    if has_detail {
        lines.push(Line::from(""));
        lines.extend(shown);
    }
    lines.push(Line::from(""));
    let key = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);
    let mut footer = vec![
        Span::styled("[y]", key),
        Span::raw(" allow   "),
        Span::styled("[a]", key),
        Span::raw(" always   "),
        Span::styled("[n]", key),
        Span::raw(" deny"),
    ];
    if total > shown_n {
        footer.push(Span::styled(
            format!("   ↑↓ scroll {}–{}/{}", offset + 1, offset + shown_n, total),
            Style::new().fg(Color::DarkGray),
        ));
    }
    lines.push(Line::from(footer));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(BRAND_MAGENTA))
        .padding(Padding::horizontal(1))
        .title(format!(" permission · {} ", prompt.tool_name));
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::new().bg(POPUP_BG)),
        rect,
    );
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

fn fmt_tokens(n: u64) -> String {
    if n >= 10_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{ContextBreakdown, SessionInfo};
    use rocinante_core::agent::events::LoopSummary;

    #[test]
    fn fmt_tokens_humanizes_large_counts() {
        assert_eq!(fmt_tokens(0), "0");
        assert_eq!(fmt_tokens(9_999), "9999");
        assert_eq!(fmt_tokens(12_345), "12.3k");
    }

    #[test]
    fn centered_never_exceeds_area() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 5,
        };
        let r = centered(area, 72, 20);
        assert_eq!((r.width, r.height), (10, 5));
        assert_eq!((r.x, r.y), (0, 0));
    }

    #[test]
    fn wordmark_rows_have_equal_width() {
        let rows = wordmark_rows();
        let width = |s: &str| s.chars().count();
        let total = width(&rows[0].0) + width(&rows[0].1);
        for (roci, nante) in &rows {
            assert_eq!(width(roci) + width(nante), total, "ragged wordmark row");
        }
        assert!(
            (63..=72).contains(&total),
            "wordmark width {total} outside 63..=72"
        );
    }

    #[test]
    fn every_glyph_is_five_rows_of_equal_width() {
        for c in "ROCINATE".chars() {
            let g = glyph(c);
            let w = g[0].chars().count();
            assert!(w > 0, "glyph {c} is empty");
            for row in g {
                assert_eq!(row.chars().count(), w, "glyph {c} has ragged rows");
            }
        }
    }

    #[test]
    fn the_selection_is_painted_under_the_text() {
        let mut a = App::new("m".into(), Mode::Normal, (60, 20), vec![]);
        a.interacted = true;
        a.cells.push(Cell::Assistant("alpha beta gamma".into()));
        let draw = |a: &App| {
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 20)).unwrap();
            term.draw(|f| view(a, f)).unwrap();
            term.backend().buffer().clone()
        };
        let buf = draw(&a);
        let v = a.transcript_view.get();
        assert_eq!(v.shown, 1, "the view records what it drew");
        let row = v.area.y;
        let line: String = (0..60)
            .map(|x| buf[(x, row)].symbol().to_string())
            .collect();
        let beta = line.find("beta").unwrap() as u16 - v.area.x;
        a.selection = Some(Selection {
            anchor: (v.first, usize::from(beta)),
            head: (v.first, usize::from(beta) + 4),
        });
        let buf = draw(&a);
        let bg = |x: u16| buf[(v.area.x + x, row)].bg;
        assert_eq!(bg(beta), SELECTION_BG);
        assert_eq!(bg(beta + 3), SELECTION_BG);
        assert_ne!(
            bg(beta + 4),
            SELECTION_BG,
            "the head's column is not included"
        );
        assert_ne!(bg(beta - 1), SELECTION_BG);
    }

    #[test]
    fn a_question_card_shows_the_recommendation_and_room_for_your_own() {
        use rocinante_core::agent::events::AskedQuestion;
        let mut card = QuestionCard::new(
            uuid::Uuid::new_v4(),
            vec![
                AskedQuestion {
                    question: "Which database should the cache use?".into(),
                    options: vec!["Postgres".into(), "SQLite".into()],
                    recommended: true,
                    note: Some("fred's pick: needs concurrent writers".into()),
                },
                AskedQuestion {
                    question: "Name?".into(),
                    options: vec![],
                    recommended: false,
                    note: None,
                },
            ],
        );
        let text = |card: &QuestionCard| -> Vec<String> {
            question_card_lines(card, 60)
                .iter()
                .map(|l| l.to_string())
                .collect()
        };
        let lines = text(&card);
        assert_eq!(lines[0], "Which database should the cache use?");
        assert!(
            lines[2].starts_with("› 1. Postgres") && lines[2].contains("Recommended"),
            "{lines:?}"
        );
        assert!(
            lines[3].contains("fred's pick: needs concurrent writers"),
            "{lines:?}"
        );
        assert_eq!(lines[4], "  2. SQLite");
        assert_eq!(lines[5], "  3. Write your own answer…");
        assert!(lines.join(" ").contains("Esc skip"), "{lines:?}");
        card.selected = 2;
        card.draft = "Redis".into();
        assert_eq!(text(&card)[5], "› 3. Redis▌");

        card.at = 1;
        card.selected = 0;
        card.draft.clear();
        let lines = text(&card);
        assert_eq!(lines[2], "› 1. Write your own answer…▌", "{lines:?}");
        assert!(lines.join(" ").contains("← back"), "{lines:?}");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        term.draw(|f| draw_question_card(&card, f)).unwrap();
        let all: String = (0..24)
            .flat_map(|y| (0..80).map(move |x| (x, y)))
            .map(|(x, y)| term.backend().buffer()[(x, y)].symbol().to_string())
            .collect();
        assert!(all.contains("question 2 of 2"), "{all}");
    }

    #[test]
    fn the_turbo_warning_says_as_much_as_fits() {
        use rocinante_core::config::{
            TURBO_WARNING, TURBO_WARNING_MEDIUM, TURBO_WARNING_SHORT, TURBO_WARNING_TINY,
        };
        let text = |w: u16| turbo_warning_line(w).to_string();
        assert!(text(200).contains(TURBO_WARNING));
        assert!(text(110).contains(TURBO_WARNING_SHORT));
        assert!(text(70).contains(TURBO_WARNING_MEDIUM));
        assert!(text(50).contains(TURBO_WARNING_TINY));
        for w in [20u16, 50, 70, 110, 200] {
            assert_eq!(text(w).chars().count(), w as usize, "fills the row at {w}");
        }
    }

    /// While turbo is on, the warning is the row right under the input
    /// box, on the landing screen and in a session alike.
    #[test]
    fn the_turbo_warning_sits_under_the_input_box() {
        let rows = |app: &App| -> Vec<String> {
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
            term.draw(|f| view(app, f)).unwrap();
            let buf = term.backend().buffer().clone();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect()
                })
                .collect()
        };
        for interacted in [false, true] {
            let mut a = App::new("m".into(), Mode::Turbo, (120, 30), vec![]);
            a.interacted = interacted;
            let screen = rows(&a);
            let at = screen
                .iter()
                .position(|r| r.contains("TURBO: no restrictions"))
                .unwrap_or_else(|| {
                    panic!(
                        "no warning (interacted: {interacted}):\n{}",
                        screen.join("\n")
                    )
                });
            assert!(
                screen[at - 1].contains('└'),
                "the box's bottom edge is just above:\n{}",
                screen.join("\n")
            );

            a.mode = Mode::Auto;
            assert!(
                !rows(&a).iter().any(|r| r.contains("TURBO")),
                "gone outside turbo"
            );
        }
    }

    #[test]
    fn ctx_gauge_math() {
        assert_eq!(ctx_gauge(0, 32_768), "▱▱▱▱▱▱▱▱▱▱ 0%");
        assert_eq!(ctx_gauge(16_384, 32_768), "▰▰▰▰▰▱▱▱▱▱ 50%");
        assert_eq!(ctx_gauge(100_000, 32_768), "▰▰▰▰▰▰▰▰▰▰ 100%");
        assert_eq!(ctx_gauge(123, 0), "▱▱▱▱▱▱▱▱▱▱ 0%", "no num_ctx, no gauge");
    }

    #[test]
    fn pick_tip_is_deterministic() {
        assert_eq!(pick_tip("abcde"), TIPS[0]);
        assert_eq!(pick_tip("abcdef"), TIPS[1]);
        assert_eq!(pick_tip("abcdefg"), TIPS[2]);
        assert_eq!(pick_tip("abcdefgh"), TIPS[3]);
        assert_eq!(pick_tip("abcd"), TIPS[4]);
    }

    fn fixture() -> App {
        let mut a = App::new("glm-5.2:cloud".into(), Mode::Auto, (120, 40), vec![])
            .with_session(SessionInfo {
                agents: vec!["scout".into(), "writer".into()],
                builtin_agents: vec!["naomi".into()],
                skills: (1..=10).map(|i| format!("skill{i}")).collect(),
                mcp_tools: 3,
                lsp_available: true,
                num_ctx: 32_768,
                version: "0.2.0",
                resumed: false,
                breakdown: ContextBreakdown::default(),
                scrutiny: Default::default(),
                crew: vec!["naomi".into(), "miller".into()],
            })
            .with_resumed();
        a.think = true;
        a.prompt_tokens = 12_345;
        a.completion_tokens = 678;
        a.last_prompt_tokens = 16_384;
        a.active_agents.insert("scout".into());
        a.loops = vec![LoopSummary {
            id: 1,
            when: "every 5m".into(),
            task: "check ci".into(),
            running: false,
        }];
        a
    }

    fn flatten(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn sidebar_logo_is_two_tone_with_cyan_rules() {
        let lines = sidebar_lines(&fixture());
        // Line 0: letter-spaced ROCI magenta + NANTE cyan, both bold.
        assert_eq!(lines[0].spans[0].content, "R O C I");
        assert_eq!(lines[0].spans[0].style.fg, Some(BRAND_MAGENTA));
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(lines[0].spans[1].content, " N A N T E");
        assert_eq!(lines[0].spans[1].style.fg, Some(BRAND_CYAN));
        assert!(
            lines[0].spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        // Line 1: a single cyan triple-bar rule.
        assert!(lines[1].spans[0].content.chars().all(|c| c == '≡'));
        assert_eq!(lines[1].spans[0].style.fg, Some(BRAND_CYAN));
    }

    #[test]
    fn sidebar_sections_assemble_from_fixture() {
        let rows = flatten(&sidebar_lines(&fixture()));
        let expected = [
            "R O C I N A N T E",
            "≡≡≡≡≡≡≡≡≡≡≡≡≡≡≡≡≡",
            "v0.2.0",
            "",
            "MODEL",
            "glm-5.2:cloud",
            " AUTO  ∴ high",
            "",
            "TOKENS",
            "↑ 12.3k prompt",
            "↓ 678 completion",
            "ctx ▰▰▰▰▰▱▱▱▱▱ 50%",
            "",
            "AGENTS",
            "✓ scout",
            "○ writer",
            "",
            "SKILLS",
            "skill1",
            "skill2",
            "skill3",
            "skill4",
            "skill5",
            "skill6",
            "skill7",
            "skill8",
            "+2 more",
            "",
            "SESSION",
            "⟳ 1 every 5m · check ci",
            "mcp tools: 3",
            "lsp ready",
        ];
        assert_eq!(rows, expected);
    }

    #[test]
    fn sidebar_shows_running_agents_with_counts() {
        let mut a = fixture();
        // Three scout instances running now; writer idle.
        a.running_agents.insert("c1".into(), "scout".into());
        a.running_agents.insert("c2".into(), "scout".into());
        a.running_agents.insert("c3".into(), "scout".into());
        let rows = flatten(&sidebar_lines(&a));
        let agents_start = rows.iter().position(|r| r == "AGENTS").unwrap();
        // Running row: spinner glyph + name + ×3 (scout was also in
        // active_agents, but running wins).
        assert!(
            rows[agents_start + 1].contains("scout") && rows[agents_start + 1].contains("×3"),
            "got: {}",
            rows[agents_start + 1]
        );
        assert_eq!(rows[agents_start + 2], "○ writer");
    }

    #[test]
    fn single_running_instance_has_no_count_suffix() {
        let mut a = fixture();
        a.active_agents.clear();
        a.running_agents.insert("c1".into(), "scout".into());
        let rows = flatten(&sidebar_lines(&a));
        let scout = rows.iter().find(|r| r.contains("scout")).unwrap();
        assert!(!scout.contains("×"), "no count at 1 instance: {scout}");
    }

    #[test]
    fn sidebar_skips_empty_sections() {
        let mut a = fixture();
        a.session.agents.clear();
        a.session.skills.clear();
        a.session.mcp_tools = 0;
        a.session.lsp_available = false;
        a.loops.clear();
        a.active_agents.clear();
        let rows = flatten(&sidebar_lines(&a));
        // The idle built-in (naomi) alone must not resurrect the section.
        for header in ["AGENTS", "SKILLS", "SESSION"] {
            assert!(!rows.contains(&header.to_string()), "{header} not skipped");
        }
        assert!(rows.contains(&"TOKENS".to_string()));
    }

    #[test]
    fn builtin_agents_surface_only_while_in_use() {
        let mut a = fixture();
        let rows = flatten(&sidebar_lines(&a));
        assert!(
            !rows.iter().any(|r| r.contains("naomi")),
            "idle built-in listed: {rows:?}"
        );
        // Running: spinner row appears.
        a.running_agents.insert("c9".into(), "naomi".into());
        let rows = flatten(&sidebar_lines(&a));
        assert!(
            rows.iter().any(|r| r.contains("naomi")),
            "running built-in missing"
        );
        // Finished this turn: ✓ row remains.
        a.running_agents.clear();
        a.active_agents.insert("naomi".into());
        let rows = flatten(&sidebar_lines(&a));
        assert!(rows.contains(&"✓ naomi".to_string()), "got: {rows:?}");
    }

    fn type_str(a: &mut App, s: &str) {
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        for c in s.chars() {
            a.update(crate::app::Msg::Key(KeyEvent::new(
                ratatui::crossterm::event::KeyCode::Char(c),
                KeyModifiers::NONE,
            )));
        }
    }

    #[test]
    fn permission_detail_wraps_instead_of_truncating() {
        let long = format!("+{}", "x".repeat(95));
        let detail = format!("{long}\n-short\n@@ hunk @@");
        let lines = permission_detail_lines(&detail, 40);
        // 96 chars at width 40 → 3 wrapped rows, all green, nothing lost.
        let plus_rows: Vec<&Line> = lines
            .iter()
            .filter(|l| l.style.fg == Some(Color::Green))
            .collect();
        assert_eq!(plus_rows.len(), 3, "long + line must wrap, not truncate");
        let rejoined: String = plus_rows
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(rejoined.chars().count(), 96, "no characters dropped");
        assert!(lines.iter().any(|l| l.style.fg == Some(Color::Red)));
        assert!(lines.iter().any(|l| l.style.fg == Some(Color::Cyan)));
    }

    #[test]
    fn input_lines_wrap_at_width() {
        let mut a = App::new("m".into(), Mode::Normal, (80, 24), vec![]);
        type_str(&mut a, "abcdefghij");
        assert_eq!(flatten(&input_lines(&a, 4)), ["abcd", "efgh", "ij▌"]);
    }

    #[test]
    fn input_lines_scroll_to_keep_cursor_visible() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut a = App::new("m".into(), Mode::Normal, (80, 24), vec![]);
        type_str(&mut a, &"x".repeat(4 * (MAX_INPUT_ROWS + 3)));
        // Cursor at the end: window is the last MAX_INPUT_ROWS rows.
        let rows = flatten(&input_lines(&a, 4));
        assert_eq!(rows.len(), MAX_INPUT_ROWS);
        assert!(rows.last().unwrap().contains('▌'), "got: {rows:?}");
        // Cursor jumped home: window snaps back to the top.
        a.update(crate::app::Msg::Key(KeyEvent::new(
            KeyCode::Home,
            KeyModifiers::NONE,
        )));
        let rows = flatten(&input_lines(&a, 4));
        assert_eq!(rows.len(), MAX_INPUT_ROWS);
        assert!(rows[0].starts_with('▌'), "got: {rows:?}");
    }

    #[test]
    fn session_rows_show_slots_and_critic() {
        let mut a = fixture();
        a.slots = Some(("cloud".into(), 1, 3));
        a.scrutiny.critic = Some("kimi-k3.1-pro:cloud".into());
        let text = flatten(&sidebar_lines(&a)).join("\n");
        assert!(text.contains("slots 2/3 cloud"), "{text}");
        assert!(text.contains("⚖ critic: kimi-k3.1-pro:cloud"), "{text}");
    }

    #[test]
    fn collaborate_pane_shows_roster_and_ordered_feed() {
        use crate::app::{FeedEntry, RosterEntry};
        let mut a = fixture();
        a.roster.insert(
            "naomi".into(),
            RosterEntry {
                status: MemberStatus::Working {
                    step: "grep src/parser.rs".into(),
                    since: std::time::Instant::now(),
                },
                queued: 1,
                model: "glm-5.2:cloud".into(),
                tokens: 12_000,
                dropped: None,
            },
        );
        a.roster.insert(
            "miller".into(),
            RosterEntry {
                status: MemberStatus::WaitingSlot,
                queued: 0,
                model: "glm-5.2:cloud".into(),
                tokens: 0,
                dropped: None,
            },
        );
        a.feed.push(FeedEntry {
            from: Addr::User,
            to: Addr::Member("naomi".into()),
            text: "what are you working on?".into(),
        });
        a.feed.push(FeedEntry {
            from: Addr::Member("naomi".into()),
            to: Addr::User,
            text: "Tracing how /model switches reach TaskTool and where the pin is read, which takes a long sentence to wrap".into(),
        });
        let lines = flatten(&collaborate_lines(&a, 44));
        let text = lines.join("\n");
        assert!(text.contains("CREW") && text.contains("FEED"));
        assert!(text.contains("⏳ miller waiting for slot"), "{text}");
        assert!(text.contains("naomi grep src/parser.rs"), "{text}");
        assert!(text.contains("+1 queued"), "{text}");
        assert!(text.contains("tokens: naomi 12.0k"), "{text}");
        let ask = lines.iter().position(|l| l == "you → naomi").unwrap();
        let reply = lines.iter().position(|l| l == "naomi → you").unwrap();
        assert!(ask < reply, "oldest first");
        assert!(
            lines.iter().all(|l| l.chars().count() <= 44),
            "wrapped to the pane"
        );
    }

    #[test]
    fn empty_crew_pane_explains_how_to_start() {
        let a = fixture();
        let text = flatten(&collaborate_lines(&a, 44)).join("\n");
        assert!(text.contains("@name"), "{text}");
        assert!(text.contains("naomi, miller"), "{text}");
    }

    #[test]
    fn voice_status_names_the_speaker_and_state() {
        let view = |name: Option<&str>, state| {
            voice_span(&VoiceView::new(name.map(String::from), state))
                .content
                .into_owned()
        };
        assert_eq!(
            view(Some("Donald"), VoiceState::Listening),
            "  🎙 Donald listening"
        );
        assert_eq!(view(None, VoiceState::Listening), "  🎙 listening");
        assert_eq!(
            view(Some("Donald"), VoiceState::Hearing),
            "  ● Donald speaking"
        );
        assert_eq!(view(None, VoiceState::Transcribing), "  🎙 transcribing…");
        assert_eq!(
            view(
                None,
                VoiceState::Starting("loading the speech model".into())
            ),
            "  🎙 loading the speech model…"
        );
        let mut replying = VoiceView::new(None, VoiceState::Listening);
        replying.speaking = true;
        assert_eq!(
            voice_span(&replying).content,
            "  🔊 replying aloud · Esc stops"
        );
        replying.wake = rocinante_core::wake::WakeWord::new("Roci", &[]);
        assert_eq!(
            voice_span(&replying).content,
            "  🔊 replying aloud · say “Roci” or Esc stops"
        );
        // Waiting for the wake word, and learning a new one.
        let mut asleep = VoiceView::new(Some("Donald".into()), VoiceState::Listening);
        asleep.wake = rocinante_core::wake::WakeWord::new("Roci", &[]);
        asleep.awake = false;
        assert_eq!(voice_span(&asleep).content, "  🎙 Donald say “Roci”");
        asleep.learning = Some(crate::app::Learning {
            word: "Jarvis".into(),
            heard: vec!["jarvis".into()],
        });
        assert_eq!(voice_span(&asleep).content, "  🎙 say “Jarvis” (2/3)");
    }
}
