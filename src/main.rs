mod engine;

use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const MIN_DB: f64 = -20.0;
const MAX_DB: f64 = -1.0;
const DEFAULT_TARGET: &str = "-10";

#[derive(Clone, PartialEq)]
enum Status {
    Queued,
    Processing,
    Done,
    Skipped(String),
    Failed(String),
}

#[derive(Clone)]
struct Row {
    id: u64,
    path: PathBuf,
    status: Status,
    progress: f32,
    hold: bool, // waiting for overwrite confirmation; the worker skips held rows
    result: Option<engine::Outcome>,
}

struct Shared {
    rows: Vec<Row>,
    running: bool,
    next_id: u64,
}

#[derive(PartialEq)]
enum PendingKind {
    StartRun,
    AddedWhileRunning,
}

struct Pending {
    kind: PendingKind,
    ids: Vec<u64>,
}

struct App {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    target_text: String,
    pending: Option<Pending>,
}

fn parse_target(s: &str) -> Option<f64> {
    let v: f64 = s.trim().replace(',', ".").parse().ok()?;
    if v.is_finite() && (MIN_DB..=MAX_DB).contains(&v) {
        Some(v)
    } else {
        None
    }
}

fn is_wav(p: &Path) -> bool {
    p.is_file()
        && p.extension()
            .map(|e| e.to_string_lossy().eq_ignore_ascii_case("wav"))
            .unwrap_or(false)
}

fn settings_path() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("wav-peak-normalizer-settings.txt"))
}

fn load_setting() -> String {
    settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| parse_target(s).is_some())
        .unwrap_or_else(|| DEFAULT_TARGET.to_string())
}

fn save_setting(text: &str) {
    if let Some(p) = settings_path() {
        let _ = std::fs::write(p, text.trim()); // silently ignored if the folder isn't writable
    }
}

fn lock(m: &Arc<Mutex<Shared>>) -> MutexGuard<'_, Shared> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl App {
    fn new() -> Self {
        App {
            shared: Arc::new(Mutex::new(Shared { rows: vec![], running: false, next_id: 1 })),
            stop: Arc::new(AtomicBool::new(false)),
            target_text: load_setting(),
            pending: None,
        }
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>) {
        let mut files = vec![];
        for p in paths {
            if p.is_dir() {
                if let Ok(rd) = std::fs::read_dir(&p) {
                    let mut v: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| is_wav(p)).collect();
                    v.sort();
                    files.extend(v);
                }
            } else if is_wav(&p) {
                files.push(p);
            }
        }
        let pending_open = self.pending.is_some();
        let mut conflicts = vec![];
        {
            let mut s = lock(&self.shared);
            for f in files {
                if s.rows.iter().any(|r| r.path == f) {
                    continue;
                }
                let id = s.next_id;
                s.next_id += 1;
                let conflict = engine::dest_path(&f).exists();
                let hold = s.running && conflict;
                if conflict && (s.running || pending_open) {
                    conflicts.push(id);
                }
                s.rows.push(Row { id, path: f, status: Status::Queued, progress: 0.0, hold, result: None });
            }
        }
        if !conflicts.is_empty() {
            match &mut self.pending {
                Some(p) => p.ids.extend(conflicts),
                None => self.pending = Some(Pending { kind: PendingKind::AddedWhileRunning, ids: conflicts }),
            }
        }
    }

    fn try_start(&mut self, ctx: &egui::Context) {
        if parse_target(&self.target_text).is_none() {
            return;
        }
        let conflicts: Vec<u64> = {
            let s = lock(&self.shared);
            s.rows
                .iter()
                .filter(|r| r.status == Status::Queued && !r.hold && engine::dest_path(&r.path).exists())
                .map(|r| r.id)
                .collect()
        };
        if conflicts.is_empty() {
            self.begin_run(ctx);
        } else {
            self.pending = Some(Pending { kind: PendingKind::StartRun, ids: conflicts });
        }
    }

    fn begin_run(&mut self, ctx: &egui::Context) {
        let Some(target) = parse_target(&self.target_text) else { return };
        save_setting(&self.target_text);
        {
            let mut s = lock(&self.shared);
            if s.running {
                return;
            }
            s.running = true;
        }
        self.stop.store(false, Ordering::SeqCst);
        let shared = self.shared.clone();
        let stop = self.stop.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            loop {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let job = {
                    let mut s = lock(&shared);
                    match s.rows.iter_mut().find(|r| r.status == Status::Queued && !r.hold) {
                        Some(r) => {
                            r.status = Status::Processing;
                            r.progress = 0.0;
                            Some((r.id, r.path.clone()))
                        }
                        None => {
                            s.running = false;
                            None
                        }
                    }
                };
                let Some((id, path)) = job else {
                    ctx.request_repaint();
                    return;
                };
                let res = engine::normalize(&path, target, &stop, &mut |p| {
                    let mut s = lock(&shared);
                    if let Some(r) = s.rows.iter_mut().find(|r| r.id == id) {
                        r.progress = p;
                    }
                    drop(s);
                    ctx.request_repaint();
                });
                let mut halted = false;
                {
                    let mut s = lock(&shared);
                    if let Some(r) = s.rows.iter_mut().find(|r| r.id == id) {
                        match res {
                            Ok(o) => {
                                r.status = Status::Done;
                                r.progress = 1.0;
                                r.result = Some(o);
                            }
                            Err(engine::EngineError::Stopped) => {
                                r.status = Status::Queued;
                                r.progress = 0.0;
                                halted = true;
                            }
                            Err(engine::EngineError::Skipped(m)) => r.status = Status::Skipped(m),
                            Err(engine::EngineError::Failed(m)) => r.status = Status::Failed(m),
                        }
                    }
                }
                ctx.request_repaint();
                if halted {
                    break;
                }
            }
            lock(&shared).running = false;
            ctx.request_repaint();
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Drag and drop
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() {
            self.add_paths(dropped);
        }

        let (running, queued, done, total) = {
            let s = lock(&self.shared);
            (
                s.running,
                s.rows.iter().filter(|r| r.status == Status::Queued && !r.hold).count(),
                s.rows.iter().filter(|r| r.status == Status::Done).count(),
                s.rows.len(),
            )
        };
        let target = parse_target(&self.target_text);
        let modal_open = self.pending.is_some();

        let mut add_files = false;
        let mut add_folder = false;
        let mut start = false;
        let mut stop = false;
        let mut clear = false;

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.add_enabled_ui(!modal_open, |ui| {
                ui.horizontal(|ui| {
                    add_files = ui.button("Add files...").clicked();
                    add_folder = ui.button("Add folder...").clicked();
                    ui.separator();
                    ui.label("Target peak (dBFS):");
                    let mut te = egui::TextEdit::singleline(&mut self.target_text).desired_width(56.0);
                    if target.is_none() {
                        te = te.text_color(egui::Color32::from_rgb(230, 70, 70));
                    }
                    ui.add_enabled(!running, te);
                    if target.is_none() {
                        ui.colored_label(egui::Color32::from_rgb(230, 70, 70), "enter a value from -1 to -20");
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    start = ui.add_enabled(!running && target.is_some() && queued > 0, egui::Button::new("Start")).clicked();
                    stop = ui.add_enabled(running, egui::Button::new("Stop")).clicked();
                    clear = ui.add_enabled(done > 0, egui::Button::new("Clear finished")).clicked();
                    ui.separator();
                    let msg = if running {
                        format!("Processing... {done} of {total} done")
                    } else if total == 0 {
                        "No files yet".to_string()
                    } else {
                        format!("{done} of {total} done, {queued} waiting")
                    };
                    ui.label(msg);
                });
            });
            ui.add_space(6.0);
        });

        let rows: Vec<Row> = lock(&self.shared).rows.clone();
        let mut remove_id: Option<u64> = None;

        egui::CentralPanel::default().show(ctx, |ui| {
            if rows.is_empty() {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.heading("Drop .wav files or folders here");
                    ui.label("or use Add files... / Add folder...");
                    ui.add_space(8.0);
                    ui.label("Results are saved as <name>-N.wav in a \"normalized\" folder next to each original.");
                });
                return;
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for r in &rows {
                    ui.horizontal(|ui| {
                        let name = r.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        ui.allocate_ui_with_layout(
                            egui::vec2(210.0, 20.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_min_size(egui::vec2(210.0, 20.0));
                                ui.add(egui::Label::new(name).truncate()).on_hover_text(r.path.to_string_lossy());
                            },
                        );
                        let pct = match r.status {
                            Status::Done => 100,
                            Status::Queued => 0,
                            _ => ((r.progress * 100.0).floor() as i32).clamp(0, 99),
                        };
                        ui.add(egui::ProgressBar::new(pct as f32 / 100.0).desired_width(150.0).text(format!("{pct}%")));
                        match &r.status {
                            Status::Done => {
                                if let Some(o) = &r.result {
                                    ui.label(format!(
                                        "{:.2} -> {:.2} dBFS ({:+.2} dB)",
                                        o.peak_before_db, o.peak_after_db, o.gain_db
                                    ));
                                    if o.gain_db > 20.0 {
                                        ui.colored_label(egui::Color32::from_rgb(230, 170, 60), "large boost: noise floor raised");
                                    }
                                }
                            }
                            Status::Skipped(m) => {
                                ui.colored_label(egui::Color32::from_rgb(230, 170, 60), format!("skipped: {m}"));
                            }
                            Status::Failed(m) => {
                                ui.colored_label(egui::Color32::from_rgb(230, 70, 70), format!("failed: {m}"));
                            }
                            Status::Queued if r.hold => {
                                ui.label("waiting for confirmation");
                            }
                            Status::Queued => {
                                if !running && !modal_open && ui.small_button("Remove").clicked() {
                                    remove_id = Some(r.id);
                                }
                            }
                            Status::Processing => {}
                        }
                    });
                }
            });
        });

        // Overwrite confirmation dialog
        let mut resolve: Option<bool> = None; // Some(true)=overwrite, Some(false)=cancel
        if let Some(p) = &self.pending {
            egui::Window::new("Overwrite existing files?")
                .collapsible(false)
                .resizable(true)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .default_width(520.0)
                .show(ctx, |ui| {
                    let dests: Vec<String> = rows
                        .iter()
                        .filter(|r| p.ids.contains(&r.id))
                        .map(|r| engine::dest_path(&r.path).to_string_lossy().into_owned())
                        .collect();
                    ui.label(format!(
                        "{} file{} in the normalized folder already exist and would be replaced:",
                        dests.len(),
                        if dests.len() == 1 { "" } else { "s" }
                    ));
                    egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                        for d in &dests {
                            ui.label(d);
                        }
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Overwrite").clicked() {
                            resolve = Some(true);
                        }
                        if ui.button("Cancel").clicked() {
                            resolve = Some(false);
                        }
                    });
                });
        }

        // Apply actions
        if add_files {
            if let Some(f) = rfd::FileDialog::new().add_filter("WAV audio", &["wav", "WAV", "Wav"]).pick_files() {
                self.add_paths(f);
            }
        }
        if add_folder {
            if let Some(d) = rfd::FileDialog::new().pick_folder() {
                self.add_paths(vec![d]);
            }
        }
        if start {
            self.try_start(ctx);
        }
        if stop {
            self.stop.store(true, Ordering::SeqCst);
        }
        if clear {
            lock(&self.shared).rows.retain(|r| r.status != Status::Done);
        }
        if let Some(id) = remove_id {
            lock(&self.shared).rows.retain(|r| r.id != id);
        }
        if add_files || add_folder || start || stop || clear || remove_id.is_some() || resolve.is_some() {
            ctx.request_repaint(); // show the result of the click right away, even without mouse movement
        }
        if let Some(choice) = resolve {
          if let Some(p) = self.pending.take() {
            match (p.kind, choice) {
                (PendingKind::StartRun, true) => self.begin_run(ctx),
                (PendingKind::StartRun, false) => {}
                (PendingKind::AddedWhileRunning, true) => {
                    for r in lock(&self.shared).rows.iter_mut().filter(|r| p.ids.contains(&r.id)) {
                        r.hold = false;
                    }
                }
                (PendingKind::AddedWhileRunning, false) => {
                    lock(&self.shared).rows.retain(|r| !p.ids.contains(&r.id));
                }
            }
          }
        }
    }
}

fn cli(args: &[String]) -> i32 {
    let Some(target) = args.first().and_then(|a| parse_target(a)) else {
        eprintln!("usage: wav-peak-normalizer --cli <target dBFS, -1..-20> <file.wav>...");
        return 2;
    };
    let mut code = 0;
    for f in &args[1..] {
        let p = PathBuf::from(f);
        match engine::normalize(&p, target, &AtomicBool::new(false), &mut |_| {}) {
            Ok(o) => println!(
                "{f}: {:.2} -> {:.2} dBFS ({:+.2} dB) saved {}",
                o.peak_before_db,
                o.peak_after_db,
                o.gain_db,
                engine::dest_path(&p).display()
            ),
            Err(engine::EngineError::Skipped(m)) => println!("{f}: skipped ({m})"),
            Err(engine::EngineError::Failed(m)) => {
                println!("{f}: failed ({m})");
                code = 1;
            }
            Err(engine::EngineError::Stopped) => {}
        }
    }
    code
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|a| a == "--cli").unwrap_or(false) {
        std::process::exit(cli(&args[1..]));
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([780.0, 520.0]).with_min_inner_size([620.0, 320.0]),
        ..Default::default()
    };
    // Any non-flag arguments (files or folders) are queued at launch, e.g. via "Open with".
    let initial: Vec<PathBuf> = args.iter().filter(|a| !a.starts_with("--")).map(PathBuf::from).collect();
    eframe::run_native(
        "WAV Peak Normalizer",
        options,
        Box::new(move |_cc| {
            let mut app = App::new();
            app.add_paths(initial);
            Ok(Box::new(app))
        }),
    )
}
