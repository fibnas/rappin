// src/main.rs
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use dirs::home_dir;
use once_cell::sync::Lazy;
use phf::phf_map;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph, Wrap},
    Terminal,
};
use regex::Regex;
use rusty_audio::Audio;
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------
// 1. Embedded rhyme data (CMUdict subset)
// ---------------------------------------------------------------------
static CMU_RAW: Lazy<HashMap<&'static str, &'static str>> = Lazy::new(|| {
    let map = phf_map! {
        "cat" => "K AE1 T",
        "hat" => "HH AE1 T",
        "bat" => "B AE1 T",
        "dog" => "D AO1 G",
        "fog" => "F AO1 G",
        "log" => "L AO1 G",
        // Extend with full CMUdict in production
    };
    map.entries().map(|(&k, &v)| (k, v)).collect()
});

// ---------------------------------------------------------------------
// 2. Stanza schemes
// ---------------------------------------------------------------------
static SCHEMES: Lazy<HashMap<&'static str, (&'static str, usize)>> = Lazy::new(|| {
    let map = phf_map! {
        "aabb" => ("AABB (Couplet)", 4),
        "abab" => ("ABAB (Alternate)", 4),
        "sonnet" => ("Shakespearean Sonnet (ABAB CDCD EFEF GG)", 14),
        "haiku" => ("Haiku (5-7-5)", 3),
        "rap16" => ("Rap Verse (16 rappin)", 16),
        "villanelle" => ("Villanelle (refrains)", 19),
    };
    map.entries().map(|(&k, &v)| (k, v)).collect()
});

static HTTP_CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .user_agent("rappin/0.1.0")
        .build()
        .expect("failed to build HTTP client")
});

// ---------------------------------------------------------------------
// 3. Datamuse model
// ---------------------------------------------------------------------
#[derive(Deserialize)]
struct DatamuseWord {
    word: String,
}

// ---------------------------------------------------------------------
// 4. Core state
// ---------------------------------------------------------------------
#[derive(Clone, Default)]
struct Poem {
    lines: Vec<String>,
    scheme: Option<String>,
}

struct App {
    input: String,
    poem: Poem,
    current_path: Option<PathBuf>,
    dirty: bool,
    suggestions: Vec<String>,
    stanza_preview: Vec<String>,
    meter: Vec<usize>,
    status: String,
    audio: Audio,
    bpm: Option<u64>,
    tx: mpsc::UnboundedSender<Task>,
    dialog: Option<Dialog>,
    pending_exit: bool,
    should_quit: bool,
}

impl Default for App {
    fn default() -> Self {
        let (tx, _) = mpsc::unbounded_channel();
        Self {
            input: String::new(),
            poem: Poem::default(),
            current_path: None,
            dirty: false,
            suggestions: Vec::new(),
            stanza_preview: Vec::new(),
            meter: Vec::new(),
            status: String::new(),
            audio: Audio::new(),
            bpm: None,
            tx,
            dialog: None,
            pending_exit: false,
            should_quit: false,
        }
    }
}

// ---------------------------------------------------------------------
// 5. Async tasks
// ---------------------------------------------------------------------
enum Task {
    FetchRhymes(String),
    SuggestStanza(usize),
    ApiStanzaProposal(String),
}

#[derive(Clone, Copy)]
enum FilePromptAction {
    Open,
    SaveAs,
}

impl FilePromptAction {
    fn title(self) -> &'static str {
        match self {
            FilePromptAction::Open => "Open File Path",
            FilePromptAction::SaveAs => "Save As Path",
        }
    }
}

enum PendingAction {
    New,
    Open(PathBuf),
}

enum Dialog {
    FilePrompt {
        action: FilePromptAction,
        buffer: String,
        message: String,
    },
    ConfirmDiscard {
        action: PendingAction,
        message: String,
    },
}

// ---------------------------------------------------------------------
// 6. Entry point
// ---------------------------------------------------------------------
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Audio (optional beep.wav next to Cargo.toml)
    let audio = Audio::new();
    // audio.add("beep", "beep.wav");

    // Async channel
    let (tx, mut rx) = mpsc::unbounded_channel();

    // Terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // App
    let mut app = App {
        audio,
        tx: tx.clone(),
        ..Default::default()
    };

    let tick_rate = Duration::from_millis(250);
    let mut last_tick = Instant::now();

    // Metronome task
    let metro_tx = tx.clone();
    tokio::spawn(async move {
        let bpm: Option<u64> = None;
        loop {
            if let Some(b) = bpm {
                tokio::time::sleep(Duration::from_millis(60_000 / b)).await;
                let _ = metro_tx.send(Task::FetchRhymes(".".to_string()));
            } else {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    });

    // Main loop
    loop {
        terminal.draw(|f| ui(f, &app))?;

        let timeout = tick_rate.saturating_sub(last_tick.elapsed());
        if crossterm::event::poll(timeout)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    if handle_control_shortcut(&key, &mut app) {
                        // handled by shortcut
                    } else {
                        match key.code {
                            KeyCode::Esc => handle_escape(&mut app),
                            KeyCode::Enter => handle_enter(&mut app).await,
                            KeyCode::Char(c) => handle_char(c, &mut app),
                            KeyCode::Backspace => handle_backspace(&mut app),
                            _ => {}
                        }
                    }
                }
            }
        }

        if app.should_quit {
            break;
        }

        // Process async results
        if last_tick.elapsed() >= tick_rate {
            while let Ok(task) = rx.try_recv() {
                match task {
                    Task::FetchRhymes(word) => {
                        app.suggestions = fetch_rhymes(&word).await;
                    }
                    Task::SuggestStanza(cnt) => {
                        app.stanza_preview =
                            generate_local_stanza(app.poem.lines.last().cloned(), cnt);
                    }
                    Task::ApiStanzaProposal(prompt) => {
                        app.stanza_preview = fetch_ai_stanza(&prompt).await;
                    }
                }
            }
            last_tick = Instant::now();
        }

        // Metronome beep
        if let Some(bpm) = app.bpm {
            if last_tick.elapsed() >= Duration::from_millis(60_000 / bpm) {
                app.audio.play("beep");
            }
        }
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    Ok(())
}

// ---------------------------------------------------------------------
// 7. UI
// ---------------------------------------------------------------------
fn ui(f: &mut ratatui::Frame, app: &App) {
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(f.area());

    let file_name = app
        .current_path
        .as_ref()
        .map(|p| format_path(p))
        .unwrap_or_else(|| "Untitled".to_string());
    let mut current_spans = vec![
        Span::raw("Current: "),
        Span::styled(file_name, Style::default().fg(Color::Cyan)),
    ];
    if app.dirty {
        current_spans.push(Span::styled(" *", Style::default().fg(Color::Yellow)));
    }

    let menu_lines = vec![
        Line::from(vec![
            Span::styled("File", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw("  New (Ctrl+N)  Open (Ctrl+O)  Save (Ctrl+S)  Save As (Ctrl+Shift+S)"),
        ]),
        Line::from(current_spans),
    ];
    let menu =
        Paragraph::new(menu_lines).block(Block::default().borders(Borders::BOTTOM).title("Menu"));
    f.render_widget(menu, layout[0]);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(layout[1]);

    // Left side
    let left = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(3)])
        .split(body[0]);

    let poem_text = app.poem.lines.join("\n");
    let editor = Paragraph::new(poem_text)
        .block(Block::default().title("Poem Editor").borders(Borders::ALL))
        .wrap(Wrap::default());

    let (input_title, input_value, input_color) = match &app.dialog {
        Some(Dialog::FilePrompt { action, buffer, .. }) => {
            (action.title().to_string(), buffer.clone(), Color::Cyan)
        }
        _ => ("Input".to_string(), app.input.clone(), Color::Yellow),
    };
    let input = Paragraph::new(input_value)
        .block(Block::default().title(input_title).borders(Borders::ALL))
        .style(Style::default().fg(input_color));

    f.render_widget(editor, left[0]);
    f.render_widget(input, left[1]);

    // Right side
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(33),
            Constraint::Percentage(33),
            Constraint::Percentage(34),
        ])
        .split(body[1]);

    // Rhymes
    let rhyme_items: Vec<ListItem> = app
        .suggestions
        .iter()
        .map(|s| ListItem::new(s.as_str()))
        .collect();
    let rhymes = List::new(rhyme_items)
        .block(
            Block::default()
                .title("Rhyme Suggestions")
                .borders(Borders::ALL),
        )
        .highlight_style(Style::default().add_modifier(Modifier::BOLD));

    // Meter
    let meter_lines: Vec<Line> = app
        .meter
        .iter()
        .enumerate()
        .map(|(i, syl)| {
            Line::from(vec![
                Span::raw(format!("Line {}: ", i + 1)),
                Span::styled(
                    format!("{}", syl),
                    Style::default().fg(if *syl > 0 { Color::Green } else { Color::Red }),
                ),
                Span::raw(" syllables"),
            ])
        })
        .collect();
    let meter = Paragraph::new(meter_lines).block(
        Block::default()
            .title("Meter Analysis")
            .borders(Borders::ALL),
    );

    // Preview / status
    let dialog_message = match &app.dialog {
        Some(Dialog::FilePrompt { message, .. }) => Some(message.clone()),
        Some(Dialog::ConfirmDiscard { message, .. }) => Some(message.clone()),
        None => None,
    };
    let preview_text = if let Some(message) = dialog_message {
        if app.status.is_empty() {
            message
        } else {
            format!("{}\n{}", message, app.status)
        }
    } else if !app.stanza_preview.is_empty() {
        app.stanza_preview.join("\n")
    } else {
        app.status.clone()
    };
    let preview = Paragraph::new(preview_text)
        .block(
            Block::default()
                .title("Stanza Preview / Status")
                .borders(Borders::ALL),
        )
        .wrap(Wrap::default());

    f.render_widget(rhymes, right[0]);
    f.render_widget(meter, right[1]);
    f.render_widget(preview, right[2]);
}

// ---------------------------------------------------------------------
// 8. Input handling
// ---------------------------------------------------------------------
fn handle_control_shortcut(key: &KeyEvent, app: &mut App) -> bool {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }

    if matches!(app.dialog, Some(Dialog::FilePrompt { .. })) {
        return false;
    }

    if let KeyCode::Char(c) = key.code {
        match c.to_ascii_lowercase() {
            's' => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    request_save_as(app);
                } else {
                    request_save(app);
                }
                true
            }
            'o' => {
                request_open_prompt(app);
                true
            }
            'n' => {
                request_new(app);
                true
            }
            _ => false,
        }
    } else {
        false
    }
}

fn handle_escape(app: &mut App) {
    if let Some(_) = app.dialog.take() {
        app.status = "Action cancelled.".to_string();
        app.pending_exit = false;
        return;
    }

    if app.pending_exit || !app.dirty {
        app.should_quit = true;
        return;
    }

    app.pending_exit = true;
    app.status = "Unsaved changes. Press Esc again to quit without saving.".to_string();
}

fn handle_char(c: char, app: &mut App) {
    if let Some(Dialog::FilePrompt { buffer, .. }) = app.dialog.as_mut() {
        buffer.push(c);
        return;
    }

    app.pending_exit = false;
    app.input.push(c);
}

fn handle_backspace(app: &mut App) {
    if let Some(Dialog::FilePrompt { buffer, .. }) = app.dialog.as_mut() {
        buffer.pop();
        return;
    }

    app.pending_exit = false;
    app.input.pop();
}

async fn handle_enter(app: &mut App) {
    if let Some(dialog) = app.dialog.take() {
        match dialog {
            Dialog::FilePrompt {
                action,
                buffer,
                message,
            } => {
                submit_file_prompt(app, action, buffer, message);
            }
            Dialog::ConfirmDiscard { action, .. } => {
                perform_pending_action(app, action);
            }
        }
        return;
    }

    if app.input.starts_with('/') {
        execute_command(app).await;
        app.input.clear();
        return;
    }

    if app.input.trim().is_empty() {
        return;
    }

    // Commit line
    app.poem.lines.push(app.input.clone());
    app.meter.push(count_syllables(&app.input));
    app.dirty = true;
    app.pending_exit = false;
    let last_word = extract_last_word(&app.input);
    let _ = app.tx.send(Task::FetchRhymes(last_word));
    app.input.clear();
    if let Err(err) = save_history(&app.poem) {
        app.status = format!("Could not save poem: {}", err);
    }
}

async fn execute_command(app: &mut App) {
    let raw = app.input.trim_start_matches('/').trim().to_string();
    if raw.is_empty() {
        app.status = "Type a command after '/'.".to_string();
        app.input.clear();
        return;
    }

    let mut parts = raw.splitn(2, ' ');
    let keyword = parts.next().unwrap_or_default().to_lowercase();
    let rest = parts.next().map(str::trim).unwrap_or("");
    app.input.clear();

    // /stanza <scheme>
    if keyword == "stanza" {
        if let Some((label, lines)) = SCHEMES.get(rest) {
            let _ = app.tx.send(Task::SuggestStanza(*lines));
            app.status = format!("Generating stanza using {}...", label);
            app.poem.scheme = Some(rest.to_string());
            return;
        } else {
            app.status = format!("Unknown stanza scheme: {}", rest);
            return;
        }
    } else if keyword == "beat" {
        match rest.parse::<u64>() {
            Ok(bpm) => {
                app.bpm = Some(bpm);
                app.status = format!("Metronome set to {} BPM", bpm);
                let _ = app.audio.play("beep");
                return;
            }
            Err(_) => {
                app.status = "Provide a numeric BPM value.".to_string();
                return;
            }
        }
    }

    // Simple commands
    match keyword.as_str() {
        "suggest" => {
            let prompt = app.poem.lines.join(" ");
            let _ = app.tx.send(Task::ApiStanzaProposal(prompt));
            app.status = "Requesting AI stanza...".to_string();
        }
        "meter" => {
            app.status = "Meter refreshed.".to_string();
        }
        "rhyme" => {
            if rest.is_empty() {
                app.status = "Usage: /rhyme <word>".to_string();
            } else {
                let _ = app.tx.send(Task::FetchRhymes(rest.to_string()));
                app.status = format!("Looking for rhymes with '{}'", rest);
            }
        }
        _ => app.status = format!("Unknown command: {}", raw),
    }
}

// ---------------------------------------------------------------------
// 9. File operations & dialogs
// ---------------------------------------------------------------------
fn request_new(app: &mut App) {
    app.pending_exit = false;
    if app.dirty {
        app.dialog = Some(Dialog::ConfirmDiscard {
            action: PendingAction::New,
            message: "Discard unsaved changes and start a new poem? Press Enter to confirm or Esc to cancel."
                .to_string(),
        });
        app.status = "Confirm new poem creation.".to_string();
    } else {
        perform_new(app);
    }
}

fn perform_new(app: &mut App) {
    app.poem = Poem::default();
    app.input.clear();
    app.meter.clear();
    app.suggestions.clear();
    app.stanza_preview.clear();
    app.current_path = None;
    app.dirty = false;
    app.pending_exit = false;
    app.status = "Started a new poem.".to_string();
}

fn request_open_prompt(app: &mut App) {
    app.dialog = Some(Dialog::FilePrompt {
        action: FilePromptAction::Open,
        buffer: String::new(),
        message: "Enter a file path to open (press Enter to confirm or Esc to cancel).".to_string(),
    });
    app.status = "Opening file: provide a path.".to_string();
    app.pending_exit = false;
}

fn request_save(app: &mut App) {
    if app.current_path.is_none() {
        request_save_as(app);
        return;
    }

    let path = app.current_path.clone().unwrap();
    match write_poem_to_path(&app.poem, &path) {
        Ok(()) => {
            app.dirty = false;
            app.pending_exit = false;
            app.status = format!("Saved {}", format_path(&path));
        }
        Err(err) => {
            app.status = format!("Failed to save {}: {}", format_path(&path), err);
        }
    }
}

fn request_save_as(app: &mut App) {
    let buffer = app
        .current_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    app.dialog = Some(Dialog::FilePrompt {
        action: FilePromptAction::SaveAs,
        buffer,
        message: "Enter a file path to save the poem (press Enter to confirm or Esc to cancel)."
            .to_string(),
    });
    app.status = "Save As: provide a destination path.".to_string();
    app.pending_exit = false;
}

fn submit_file_prompt(app: &mut App, action: FilePromptAction, buffer: String, message: String) {
    let trimmed = buffer.trim();
    if trimmed.is_empty() {
        app.status = "Please provide a file path.".to_string();
        app.dialog = Some(Dialog::FilePrompt {
            action,
            buffer,
            message,
        });
        return;
    }

    let path = PathBuf::from(trimmed);
    match action {
        FilePromptAction::Open => {
            if app.dirty {
                app.dialog = Some(Dialog::ConfirmDiscard {
                    action: PendingAction::Open(path),
                    message: format!(
                        "Open {} and discard unsaved changes? Press Enter to confirm or Esc to cancel.",
                        format_path(trimmed)
                    ),
                });
                app.status = "Confirm opening file to discard changes.".to_string();
                app.pending_exit = false;
            } else {
                match load_poem(app, path.clone()) {
                    Ok(()) => app.status = format!("Opened {}", format_path(&path)),
                    Err(err) => {
                        app.status = format!("Failed to open {}: {}", format_path(&path), err);
                        app.dialog = Some(Dialog::FilePrompt {
                            action,
                            buffer,
                            message,
                        });
                        app.pending_exit = false;
                        return;
                    }
                }
            }
        }
        FilePromptAction::SaveAs => match write_poem_to_path(&app.poem, &path) {
            Ok(()) => {
                app.current_path = Some(path.clone());
                app.dirty = false;
                app.pending_exit = false;
                app.status = format!("Saved {}", format_path(&path));
            }
            Err(err) => {
                let display = format_path(&path);
                app.status = format!("Failed to save {}: {}", display, err);
                app.dialog = Some(Dialog::FilePrompt {
                    action,
                    buffer,
                    message,
                });
                app.pending_exit = false;
                return;
            }
        },
    }
}

fn perform_pending_action(app: &mut App, action: PendingAction) {
    match action {
        PendingAction::New => {
            perform_new(app);
        }
        PendingAction::Open(path) => match load_poem(app, path.clone()) {
            Ok(()) => {}
            Err(err) => {
                let display = format_path(&path);
                app.status = format!("Failed to open {}: {}", display, err);
                app.dialog = Some(Dialog::FilePrompt {
                    action: FilePromptAction::Open,
                    buffer: display,
                    message: "Enter a file path to open (press Enter to confirm or Esc to cancel)."
                        .to_string(),
                });
                app.pending_exit = false;
            }
        },
    }
}

fn load_poem(app: &mut App, path: PathBuf) -> io::Result<()> {
    let contents = fs::read_to_string(&path)?;
    let lines: Vec<String> = contents
        .lines()
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect();

    app.poem.lines = lines;
    app.poem.scheme = None;
    app.meter = app
        .poem
        .lines
        .iter()
        .map(|line| count_syllables(line))
        .collect();
    app.suggestions.clear();
    if let Some(last_line) = app.poem.lines.last() {
        let last_word = extract_last_word(last_line);
        if !last_word.is_empty() {
            let _ = app.tx.send(Task::FetchRhymes(last_word));
        }
    }
    app.stanza_preview.clear();
    app.input.clear();
    app.current_path = Some(path.clone());
    app.dirty = false;
    app.pending_exit = false;
    app.status = format!("Opened {}", format_path(&path));
    Ok(())
}

fn write_poem_to_path(poem: &Poem, path: &Path) -> io::Result<()> {
    let content = if poem.lines.is_empty() {
        String::new()
    } else {
        let mut content = poem.lines.join("\n");
        content.push('\n');
        content
    };
    fs::write(path, content)
}

fn format_path(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().to_string()
}

// ---------------------------------------------------------------------
// 10. Rhyme engine
// ---------------------------------------------------------------------
async fn fetch_rhymes(word: &str) -> Vec<String> {
    let lower = word.to_lowercase();
    let locals = lookup_local_rhymes(&lower);
    if !locals.is_empty() {
        return locals;
    }

    // Datamuse fallback
    let url = format!("https://api.datamuse.com/words?rel_rhy={}&max=10", word);
    match HTTP_CLIENT.get(&url).send().await {
        Ok(resp) => match resp.json::<Vec<DatamuseWord>>().await {
            Ok(words) => words.into_iter().map(|w| w.word).collect(),
            Err(_) => vec!["(API error)".to_string()],
        },
        Err(_) => vec!["(Network error)".to_string()],
    }
}

// ---------------------------------------------------------------------
// 11. Syllable counter
// ---------------------------------------------------------------------
fn count_syllables(line: &str) -> usize {
    let re = Regex::new(r"[aeiouy]+").unwrap();
    line.split_whitespace()
        .map(|w| {
            let lower = w.to_lowercase();
            let mut cnt = re.find_iter(&lower).count();
            if lower.ends_with('e') && cnt > 1 {
                cnt -= 1;
            }
            cnt.max(1)
        })
        .sum()
}

// ---------------------------------------------------------------------
// 12. Helpers
// ---------------------------------------------------------------------
fn extract_last_word(line: &str) -> String {
    line.split_whitespace()
        .last()
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_string()
}

// Local stanza generator
fn generate_local_stanza(last_line: Option<String>, line_count: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(line_count);
    if let Some(line) = last_line {
        let word = extract_last_word(&line);
        let rhymes = lookup_local_rhymes(&word);
        if rhymes.is_empty() {
            for i in 0..line_count {
                out.push(format!("Line {}: <add a fresh rhyme>", i + 1));
            }
        } else {
            for i in 0..line_count {
                let rhyme = rhymes[i % rhymes.len()].clone();
                out.push(format!("Line {}: <your words> {}", i + 1, rhyme));
            }
        }
    } else {
        for i in 0..line_count {
            out.push(format!("Line {}: <start typing>", i + 1));
        }
    }
    out
}

fn lookup_local_rhymes(word: &str) -> Vec<String> {
    let lower = word.to_lowercase();
    let Some(target_phoneme) = CMU_RAW.get(lower.as_str()) else {
        return Vec::new();
    };

    let mut locals: Vec<String> = CMU_RAW
        .iter()
        .filter_map(|(candidate, phoneme)| {
            if phoneme == target_phoneme {
                Some(candidate.to_string())
            } else {
                None
            }
        })
        .collect();
    locals.sort();
    locals
}

// ---------------------------------------------------------------------
// 13. AI placeholder
// ---------------------------------------------------------------------
async fn fetch_ai_stanza(_prompt: &str) -> Vec<String> {
    vec![
        "AI line 1".to_string(),
        "AI line 2".to_string(),
        "AI line 3".to_string(),
    ]
}

// ---------------------------------------------------------------------
// 14. Persistence
// ---------------------------------------------------------------------
fn save_history(poem: &Poem) -> io::Result<()> {
    let history_dir = match home_dir() {
        Some(dir) => dir.join(".rhymed"),
        None => return Ok(()),
    };
    fs::create_dir_all(&history_dir)?;

    let path = history_dir.join("history.json");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)?;
    serde_json::to_writer(file, &poem.lines)
        .map_err(|err| io::Error::new(io::ErrorKind::Other, err))?;
    Ok(())
}
